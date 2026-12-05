/** Resource Center 2.0 panel: unified cluster resource inventory, auto-discovered
 * hardware/runtime facts, directed network reachability matrix, distributed workspaces,
 * cross-node model services, service topology and SSH host onboarding.
 *
 * Pure projection of the Home's `/api/v4/devices/fabric` payload (backed by the
 * Rust `tofu-fabric` authority). Absent on older Homes; never guesses values.
 * Entry point: createFabricPanel. Dependencies: ui kit, i18n, devices store.
 */
import { t } from '../../i18n';
import { createButton, createDisclosureSummary, createField, toast } from '../../ui';
import { el } from './dom';
import type { DevicesStore } from './live';
import type {
  FabricNodeSummary, FabricReachabilityState, FabricResourceCenter, FabricSnapshot,
} from './model';

export type FabricTab = 'nodes' | 'models' | 'workspaces' | 'network';

export interface FabricPanelState {
  tab: FabricTab;
  selectedNodeId: string | null;
  sshFormOpen: boolean;
  busyAction: string | null;
}

export function createFabricPanelState(): FabricPanelState {
  return { tab: 'nodes', selectedNodeId: null, sshFormOpen: false, busyAction: null };
}

function networkTargetLabel(target: string): string {
  // Resource Fabric uses a separate identity for origin-scoped evidence.
  const sitePrefix = 'public-site:';
  return target.startsWith(sitePrefix)
    ? `${t('devicesPage.change.publicSiteUrl')} · ${target.slice(sitePrefix.length)}`
    : target;
}

function reachabilityBadgeClass(state: FabricReachabilityState): string {
  switch (state) {
    case 'reachable': return 'ui-badge ui-badge--success';
    case 'degraded':
    case 'auth_required':
    case 'stale': return 'ui-badge ui-badge--warning';
    case 'unavailable':
    case 'policy_denied': return 'ui-badge devices-fabric__badge--danger';
    default: return 'ui-badge';
  }
}

function reachabilityLabel(state: FabricReachabilityState): string {
  switch (state) {
    case 'reachable': return t('devicesPage.fabric.reach.reachable');
    case 'auth_required': return t('devicesPage.fabric.reach.authRequired');
    case 'unavailable': return t('devicesPage.fabric.reach.unavailable');
    case 'policy_denied': return t('devicesPage.fabric.reach.policyDenied');
    case 'degraded': return t('devicesPage.fabric.reach.degraded');
    case 'stale': return t('devicesPage.fabric.reach.stale');
    default: return t('devicesPage.fabric.reach.unknown');
  }
}

function metricCard(label: string, value: string): HTMLElement {
  const card = el('div', 'ui-card devices-fabric__metric');
  card.append(
    el('span', 'devices-muted', label),
    el('strong', 'devices-fabric__metric-value', value),
  );
  return card;
}

function renderNodeDetail(
  node: FabricNodeSummary,
  store: DevicesStore,
  state: FabricPanelState,
  rerender: () => void,
): HTMLElement {
  const panel = el('div', 'ui-card ui-stack devices-fabric__detail');
  const head = el('div', 'ui-row ui-row--between ui-row--wrap');
  const titleWrap = el('div', 'ui-stack');
  titleWrap.append(
    el('h3', 'devices-fabric__detail-title', node.name),
    el('p', 'devices-muted', `${node.id} · ${node.access.join(' / ')}`),
  );
  head.append(titleWrap);

  const actions = el('div', 'ui-row ui-row--wrap');
  actions.append(el(
    'span',
    node.online ? 'ui-badge ui-badge--success' : 'ui-badge',
    node.online ? t('devicesPage.state.online') : t('devicesPage.state.offline'),
  ));
  if (node.access.includes('ssh') && store.client.discoverSshHost) {
    const discoverFn = store.client.discoverSshHost;
    const btn = createButton({
      label: t('devicesPage.fabric.discover'),
      variant: 'secondary',
      size: 'sm',
      disabled: state.busyAction === `discover:${node.id}`,
      onClick: async () => {
        state.busyAction = `discover:${node.id}`;
        rerender();
        try {
          await discoverFn(node.id);
          toast(t('devicesPage.fabric.discoverDone', { name: node.name }), { variant: 'success' });
          await store.refresh();
        } catch (error) {
          toast(error instanceof Error ? error.message : String(error), { variant: 'error' });
        } finally {
          state.busyAction = null;
          rerender();
        }
      },
    });
    btn.dataset.fabricAction = `discover:${node.id}`;
    actions.append(btn);
  }
  head.append(actions);
  panel.append(head);

  const hw = el('div', 'devices-fabric__hw');
  if (node.compute) {
    if (node.compute.cpu_cores !== undefined) {
      hw.append(metricCard(t('devicesPage.fabric.cpu'), `${node.compute.cpu_cores}`));
    }
    if (node.compute.memory_gib !== undefined) {
      hw.append(metricCard(t('devicesPage.fabric.ram'), `${node.compute.memory_gib} GiB`));
    }
    const accs = node.compute.accelerators || [];
    if (accs.length) {
      const text = accs.map(a => {
        const mem = a.memory_gib_per_device ? ` · ${a.memory_gib_per_device} GiB` : '';
        return `${a.count}× ${a.model || a.kind}${mem}`;
      }).join(', ');
      hw.append(metricCard(t('devicesPage.fabric.gpu'), text));
    }
  }
  if (node.storage) {
    const format = new Intl.NumberFormat();
    hw.append(metricCard(t('devicesPage.fabric.storageAvailable', {
      total: format.format(node.storage.disk_total_gib),
    }), `${format.format(node.storage.disk_free_gib)} GiB`));
  }
  if (hw.childElementCount) panel.append(hw);

  const runtimes = node.runtimes || [];
  if (runtimes.length) {
    const sec = el('div', 'devices-fabric__sub');
    sec.append(el('h4', '', t('devicesPage.fabric.runtimes')));
    const chips = el('div', 'ui-row ui-row--wrap');
    for (const rt of runtimes) chips.append(el('span', 'ui-badge devices-chip', rt));
    sec.append(chips);
    panel.append(sec);
  }

  const reach = node.reachability || [];
  if (reach.length) {
    const sec = el('div', 'devices-fabric__sub');
    sec.append(el('h4', '', t('devicesPage.fabric.directReachability')));
    const list = el('ul', 'devices-fabric__kv-list');
    for (const cell of reach) {
      const li = el('li', 'devices-fabric__kv');
      const target = el('code', '', networkTargetLabel(cell.target));
      const badge = el('span', reachabilityBadgeClass(cell.state), reachabilityLabel(cell.state));
      li.append(target, badge);
      list.append(li);
    }
    sec.append(list);
    panel.append(sec);
  }

  const shared = node.shared_resources || [];
  if (shared.length) {
    const sec = el('div', 'devices-fabric__sub');
    sec.append(el('h4', '', t('devicesPage.fabric.sharedResources')));
    const list = el('ul', 'devices-fabric__kv-list');
    for (const exp of shared) {
      const li = el('li', 'devices-fabric__kv');
      li.append(
        el('span', '', `${networkTargetLabel(exp.target)} (${exp.provider_node_id})`),
        el('span', exp.authorized ? 'ui-badge ui-badge--success' : 'ui-badge ui-badge--warning',
          exp.authorized ? t('devicesPage.fabric.authorized') : t('devicesPage.fabric.authPending')),
      );
      list.append(li);
    }
    sec.append(list);
    panel.append(sec);
  }

  if (node.resources.length) {
    const sec = el('div', 'devices-fabric__sub');
    sec.append(el('h4', '', t('devicesPage.fabric.nodeResources')));
    const list = el('ul', 'devices-fabric__kv-list');
    for (const res of node.resources) {
      const li = el('li', 'devices-fabric__kv');
      const desc = res.root ? `${res.name} (${res.root})` : res.name;
      li.append(
        el('span', '', `${desc} · ${res.kind}`),
        el('span', 'ui-badge', res.capabilities.length ? res.capabilities.join(', ') : res.health),
      );
      list.append(li);
    }
    sec.append(list);
    panel.append(sec);
  }

  return panel;
}

function renderNodesTab(
  center: FabricResourceCenter,
  store: DevicesStore,
  state: FabricPanelState,
  rerender: () => void,
): HTMLElement {
  const split = el('div', 'devices-fabric__split');
  const list = el('ul', 'devices-fabric__node-list');
  const selectedId = (state.selectedNodeId && center.nodes.some(n => n.id === state.selectedNodeId))
    ? state.selectedNodeId : (center.nodes[0]?.id ?? null);
  state.selectedNodeId = selectedId;

  for (const node of center.nodes) {
    const item = el('li', `devices-fabric__node-item${node.id === selectedId ? ' devices-fabric__node-item--active' : ''}`);
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'devices-fabric__node-btn';
    button.dataset.fabricNode = node.id;
    button.addEventListener('click', () => {
      state.selectedNodeId = node.id;
      rerender();
    });
    const dot = el('span', `devices-dot devices-dot--${node.online ? 'online' : 'offline'}`);
    dot.setAttribute('aria-hidden', 'true');
    const metaParts = [node.access.join('/')];
    if (node.compute?.cpu_cores) metaParts.push(`${node.compute.cpu_cores}C`);
    const label = el('span', 'devices-fabric__node-name', node.name);
    const sub = el('span', 'devices-muted', metaParts.join(' · '));
    const text = el('span', 'devices-fabric__node-text');
    text.append(label, sub);
    button.append(dot, text);
    item.append(button);
    list.append(item);
  }
  split.append(list);

  const selected = center.nodes.find(n => n.id === selectedId);
  if (selected) {
    split.append(renderNodeDetail(selected, store, state, rerender));
  }
  return split;
}

function renderModelsTab(center: FabricResourceCenter): HTMLElement {
  const wrap = el('div', 'ui-stack');
  const rows: Array<{ node: FabricNodeSummary; res: FabricNodeSummary['resources'][number] }> = [];
  for (const node of center.nodes) {
    for (const res of node.resources) {
      if (res.kind === 'model_service') rows.push({ node, res });
    }
  }
  if (!rows.length) {
    wrap.append(el('p', 'devices-muted', t('devicesPage.fabric.noModels')));
    return wrap;
  }
  const list = el('ul', 'devices-fabric__kv-list');
  for (const { node, res } of rows) {
    const li = el('li', 'ui-card devices-fabric__kv');
    li.append(
      el('div', '', `${res.name} · ${node.name} (${node.access.join('/')})`),
      el('span', res.health === 'healthy' ? 'ui-badge ui-badge--success' : 'ui-badge ui-badge--warning',
        res.capabilities.length ? res.capabilities.join(', ') : res.health),
    );
    list.append(li);
  }
  wrap.append(list);
  return wrap;
}

function renderWorkspacesTab(center: FabricResourceCenter): HTMLElement {
  const wrap = el('div', 'ui-stack');
  if (!center.workspaces.length) {
    wrap.append(el('p', 'devices-muted', t('devicesPage.fabric.noWorkspaces')));
    return wrap;
  }
  for (const ws of center.workspaces) {
    const card = el('div', 'ui-card ui-stack');
    card.append(el('h3', 'devices-fabric__detail-title', `${ws.name} (${ws.id})`));
    const list = el('ul', 'devices-fabric__kv-list');
    for (const b of ws.bindings) {
      const li = el('li', 'devices-fabric__kv');
      li.append(
        el('code', '', `${b.alias}/ → ${b.node_id}:${b.resource_id}`),
        el('span', 'ui-badge', b.mode),
      );
      list.append(li);
    }
    card.append(list);
    wrap.append(card);
  }
  return wrap;
}

function renderNetworkAndServicesTab(center: FabricResourceCenter): HTMLElement {
  const wrap = el('div', 'ui-stack');
  const matrix = center.reachability_matrix;
  if (matrix && matrix.targets.length) {
    const box = el('div', 'ui-card ui-stack');
    box.append(el('h3', 'devices-fabric__detail-title', t('devicesPage.fabric.reachMatrix')));
    const tableWrap = el('div', 'devices-fabric__table-wrap');
    const table = document.createElement('table');
    table.className = 'devices-fabric__matrix';
    const thead = document.createElement('thead');
    const hr = document.createElement('tr');
    hr.append(el('th', '', t('devicesPage.fabric.tab.nodes')));
    for (const target of matrix.targets) hr.append(el('th', '', networkTargetLabel(target)));
    thead.append(hr);
    table.append(thead);
    const tbody = document.createElement('tbody');
    for (const row of matrix.rows) {
      const tr = document.createElement('tr');
      tr.append(el('td', '', row.node_id));
      for (const cell of row.cells) {
        const td = document.createElement('td');
        td.append(el('span', reachabilityBadgeClass(cell.state), reachabilityLabel(cell.state)));
        tr.append(td);
      }
      tbody.append(tr);
    }
    table.append(tbody);
    tableWrap.append(table);
    box.append(tableWrap);
    wrap.append(box);
  }

  const exports = center.network_exports || [];
  const delegated = center.delegated_public_web || [];
  if (exports.length || delegated.length) {
    const box = el('div', 'ui-card ui-stack');
    box.append(el('h3', 'devices-fabric__detail-title', t('devicesPage.fabric.exports')));
    const list = el('ul', 'devices-fabric__kv-list');
    const names = new Map(center.nodes.map(node => [node.id, node.name]));
    const providersByTarget = new Map(delegated.map(grant => [grant.target, new Set<string>()]));
    for (const exp of exports) {
      const providerIds = providersByTarget.get(exp.target);
      if (providerIds) {
        if (exp.authorized) providerIds.add(exp.provider_node_id);
        continue;
      }
      const li = el('li', 'devices-fabric__kv');
      li.append(
        el('span', '', `${networkTargetLabel(exp.target)} ← ${exp.provider_node_id} (${exp.bridge_kind})`),
        el('span', exp.authorized ? 'ui-badge ui-badge--success' : 'ui-badge ui-badge--warning',
          exp.authorized ? t('devicesPage.fabric.authorized') : t('devicesPage.fabric.authPending')),
      );
      list.append(li);
    }
    for (const grant of delegated) {
      const providers = Array.from(providersByTarget.get(grant.target) || [], id => names.get(id) || id);
      const label = providers.length > 0
        ? `${networkTargetLabel(grant.target)} ← ${providers.join(', ')}`
        : networkTargetLabel(grant.target);
      const li = el('li', 'devices-fabric__kv');
      li.append(
        el('span', '', label),
        el('span', providers.length ? 'ui-badge ui-badge--success' : 'ui-badge ui-badge--warning',
          t(providers.length ? 'devicesPage.fabric.authorized' : 'devicesPage.fabric.waitingForDelegatedProvider')),
      );
      list.append(li);
    }
    box.append(list);
    wrap.append(box);
  }

  if (center.services.length) {
    const box = el('div', 'ui-card ui-stack');
    box.append(el('h3', 'devices-fabric__detail-title', t('devicesPage.fabric.services')));
    const list = el('ul', 'devices-fabric__kv-list');
    for (const svc of center.services) {
      const li = el('li', 'devices-fabric__kv');
      const deps = svc.dependencies.length ? ` → [${svc.dependencies.join(', ')}]` : '';
      const rev = svc.revision ? ` @${svc.revision}` : '';
      li.append(
        el('span', '', `${svc.id} (${svc.node_id} · ${svc.environment}${rev})${deps}`),
        el('span', svc.health === 'healthy' ? 'ui-badge ui-badge--success' : 'ui-badge ui-badge--warning', svc.health),
      );
      list.append(li);
    }
    box.append(list);
    wrap.append(box);
  }

  if (!wrap.childElementCount) {
    wrap.append(el('p', 'devices-muted', t('devicesPage.fabric.noNetwork')));
  }
  return wrap;
}

function renderSshForm(
  fabric: FabricSnapshot,
  store: DevicesStore,
  state: FabricPanelState,
  rerender: () => void,
  review?: (id: string) => void,
): HTMLElement {
  const form = document.createElement('form');
  form.className = 'ui-card ui-stack devices-fabric__ssh-form';
  form.append(el('h3', 'devices-fabric__detail-title', t('devicesPage.fabric.addSshTitle')));

  const hostField = createField({ label: t('devicesPage.fabric.sshHost'), size: 'sm' });
  (hostField.control as HTMLInputElement).placeholder = 'compute.example.com';
  const userField = createField({ label: t('devicesPage.fabric.sshUser'), size: 'sm' });
  const portField = createField({ label: t('devicesPage.fabric.sshPort'), value: '22', size: 'sm' });
  const knownHostsField = createField({ label: t('devicesPage.fabric.sshKnownHosts'), value: '~/.ssh/known_hosts', size: 'sm' });
  const keyFpField = createField({ label: t('devicesPage.fabric.sshHostKey'), size: 'sm' });
  (keyFpField.control as HTMLInputElement).placeholder = 'SHA256:…';
  const rootField = createField({ label: t('devicesPage.fabric.sshRootPath'), size: 'sm' });
  (rootField.control as HTMLInputElement).placeholder = '/srv/project';

  const grid = el('div', 'devices-fabric__ssh-grid');
  grid.append(hostField.el, userField.el, keyFpField.el);
  const advanced = el('details');
  advanced.append(createDisclosureSummary(document, t('devicesPage.resources.connections')));
  const options = el('div', 'devices-fabric__ssh-grid');
  const writeAccess = document.createElement('input');
  writeAccess.type = 'checkbox';
  const writeLabel = el('label', 'ui-row');
  writeLabel.append(writeAccess, document.createTextNode(t('devicesPage.change.readWrite')));
  options.append(portField.el, knownHostsField.el, rootField.el);
  advanced.append(options);
  if (fabric.change_drafts && review) advanced.append(writeLabel);
  form.append(grid, advanced);

  const actions = el('div', 'ui-row ui-row--wrap');
  const save = createButton({
    label: t(fabric.change_drafts && review ? 'devicesPage.change.review' : 'devicesPage.fabric.sshSave'),
    variant: 'primary',
    size: 'sm',
    type: 'submit',
    disabled: state.busyAction === 'save-ssh',
  });
  const cancel = createButton({
    label: t('devicesPage.cancel'),
    variant: 'ghost',
    size: 'sm',
    onClick: () => { state.sshFormOpen = false; rerender(); },
  });
  actions.append(save, cancel);
  form.append(actions);

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (!store.client.saveFabricConfig && !(fabric.change_drafts && store.client.createResourceChange && review)) return;
    const host = (hostField.control as HTMLInputElement).value.trim();
    const user = (userField.control as HTMLInputElement).value.trim();
    const port = Number((portField.control as HTMLInputElement).value.trim() || '22');
    const knownHosts = (knownHostsField.control as HTMLInputElement).value.trim();
    const hostKey = (keyFpField.control as HTMLInputElement).value.trim();
    const rootPath = (rootField.control as HTMLInputElement).value.trim();
    if (!host || !user || !knownHosts || !hostKey || !Number.isInteger(port) || port < 1 || port > 65535) {
      toast(t('devicesPage.fabric.sshMissingFields'), { variant: 'error' });
      return;
    }
    const nodeId = 'ssh.' + host.toLowerCase().replace(/[^a-z\d.-]/g, '_') + '.' + port + '.' + user;
    if (fabric.config.ssh_hosts.some(entry => entry.node_id === nodeId)) {
      toast(t('devicesPage.fabric.sshExists'), { variant: 'error' });
      return;
    }
    state.busyAction = 'save-ssh';
    save.disabled = true;
    try {
      if (fabric.change_drafts && store.client.createResourceChange && review) {
        const draft = await store.client.createResourceChange({
          operation: 'register_ssh', host, user, port, host_key_sha256: hostKey,
          known_hosts: knownHosts === '~/.ssh/known_hosts' ? undefined : knownHosts,
          workspace_root: rootPath || undefined,
          workspace_write: writeAccess.checked || undefined,
        });
        state.sshFormOpen = false;
        rerender();
        review(draft.id);
        return;
      }
      if (!store.client.saveFabricConfig) return;
      const next = structuredClone(fabric.config);
      next.ssh_hosts.push({
        node_id: nodeId,
        name: host,
        online: false,
        labels: ['ssh'],
        ssh: {
          host,
          port,
          user,
          known_hosts: knownHosts,
          host_key_sha256: hostKey,
          connect_timeout_s: 15,
        },
        roots: rootPath ? [{
          resource_id: `${nodeId}.workspace`,
          name: 'workspace',
          path: rootPath,
          read_only: true,
        }] : [],
        read_write: false,
      });
      await store.client.saveFabricConfig(next, fabric.rev);
      state.sshFormOpen = false;
      toast(t('devicesPage.fabric.sshSaved', { name: nodeId }), { variant: 'success' });
      await store.refresh();
      rerender();
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), { variant: 'error' });
    } finally {
      state.busyAction = null;
      save.disabled = false;
    }
  });
  return form;
}

export function renderFabricPanel(
  fabric: FabricSnapshot,
  store: DevicesStore,
  state: FabricPanelState,
  rerender: () => void,
  review?: (id: string) => void,
): HTMLElement | null {
  if (!fabric.available || !fabric.resource_center) return null;
  const center = fabric.resource_center;
  const section = el('section', 'devices-fabric ui-stack');
  section.setAttribute('aria-labelledby', 'devicesFabricTitle');

  const header = el('div', 'ui-row ui-row--between ui-row--wrap');
  const titleBox = el('div');
  const title = el('h2', 'devices-fabric__title', t('devicesPage.fabric.title'));
  title.id = 'devicesFabricTitle';
  titleBox.append(title, el('p', 'devices-muted', t('devicesPage.fabric.subtitle')));
  header.append(titleBox);
  if (fabric.can_manage !== false && store.client.saveFabricConfig) {
    const addSsh = createButton({
      label: t('devicesPage.fabric.addSsh'),
      variant: 'secondary',
      size: 'sm',
      onClick: () => { state.sshFormOpen = !state.sshFormOpen; rerender(); },
    });
    addSsh.dataset.fabricAction = 'toggle-ssh-form';
    header.append(addSsh);
  }
  section.append(header);

  const metrics = el('div', 'devices-fabric__metrics');
  metrics.append(
    metricCard(t('devicesPage.fabric.metric.nodes'), `${center.counts.nodes_online}/${center.counts.nodes}`),
    metricCard(t('devicesPage.fabric.metric.models'), String(center.counts.model_services)),
    metricCard(t('devicesPage.fabric.metric.workspaces'), String(center.counts.workspaces)),
    metricCard(t('devicesPage.fabric.metric.services'), String(center.counts.services)),
  );
  if (center.counts.graph_entities !== undefined && center.counts.graph_edges !== undefined) {
    metrics.append(metricCard(
      t('devicesPage.fabric.metric.graph'),
      `${center.counts.graph_entities} / ${center.counts.graph_edges}`,
    ));
  }
  section.append(metrics);

  if (state.sshFormOpen) {
    section.append(renderSshForm(fabric, store, state, rerender, review));
  }

  const tabBar = el('div', 'devices-fabric__tabs ui-row ui-row--wrap');
  tabBar.setAttribute('role', 'tablist');
  const tabs: Array<{ id: FabricTab; label: string }> = [
    { id: 'nodes', label: t('devicesPage.fabric.tab.nodes') },
    { id: 'models', label: t('devicesPage.fabric.tab.models') },
    { id: 'workspaces', label: t('devicesPage.fabric.tab.workspaces') },
    { id: 'network', label: t('devicesPage.fabric.tab.network') },
  ];
  for (const tab of tabs) {
    const btn = createButton({
      label: tab.label,
      variant: state.tab === tab.id ? 'primary' : 'ghost',
      size: 'sm',
      onClick: () => { state.tab = tab.id; rerender(); },
    });
    btn.setAttribute('role', 'tab');
    btn.setAttribute('aria-selected', String(state.tab === tab.id));
    btn.dataset.fabricTab = tab.id;
    tabBar.append(btn);
  }
  section.append(tabBar);

  if (state.tab === 'nodes') section.append(renderNodesTab(center, store, state, rerender));
  else if (state.tab === 'models') section.append(renderModelsTab(center));
  else if (state.tab === 'workspaces') section.append(renderWorkspacesTab(center));
  else section.append(renderNetworkAndServicesTab(center));

  return section;
}
