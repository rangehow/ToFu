/** Searchable resource inventory, backed by the Fabric snapshot in DevicesStore. */
import { t } from '../../i18n';
import { createButton, createDisclosureSummary, createField } from '../../ui';
import { el } from './dom';
import type { FabricResourceCenter, FabricResourceSummary } from './model';

interface ResourceRow {
  key: string;
  id: string;
  name: string;
  kind: string;
  location: string;
  status: string;
  capabilities: readonly string[];
  details: readonly string[];
}

const kindLabels = {
  workspace: 'devicesPage.resources.workspace',
  model_service: 'devicesPage.resources.model',
  compute: 'devicesPage.resources.compute',
  service: 'devicesPage.resources.service',
  browser: 'devicesPage.resources.browser',
  terminal: 'devicesPage.resources.terminal',
} as const;

const healthLabels = {
  healthy: 'devicesPage.resources.available',
  degraded: 'devicesPage.fabric.reach.degraded',
  offline: 'devicesPage.resources.offline',
  unknown: 'devicesPage.fabric.reach.unknown',
} as const;

function rows(center: FabricResourceCenter): ResourceRow[] {
  const nodeNames = new Map(center.nodes.map(node => [node.id, node.name]));
  const result: ResourceRow[] = center.nodes.flatMap(node => node.resources.map(
    (resource: FabricResourceSummary): ResourceRow => ({
      key: node.id + '/' + resource.id,
      id: resource.id,
      name: resource.name,
      kind: t(kindLabels[resource.kind]),
      location: node.name,
      status: resource.health === 'healthy' && !resource.capabilities.length
        ? t('devicesPage.fabric.discovered') : t(healthLabels[resource.health]),
      capabilities: resource.capabilities,
      details: [resource.root, resource.filesystem_id].filter((value): value is string => Boolean(value)),
    })));
  for (const node of center.nodes) {
    for (const [index, accelerator] of (node.compute?.accelerators ?? []).entries()) {
      result.push({
        key: node.id + '/accelerator/' + index, id: node.id,
        name: accelerator.model || accelerator.kind,
        kind: t('devicesPage.resources.compute'), location: node.name,
        status: t(node.online ? 'devicesPage.fabric.discovered' : 'devicesPage.resources.offline'),
        capabilities: [], details: [String(accelerator.count) + ' × ' + accelerator.kind],
      });
    }
  }
  for (const workspace of center.workspaces) {
    result.push({
      key: 'workspace/' + workspace.id, id: workspace.id, name: workspace.name,
      kind: t('devicesPage.fabric.tab.workspaces'),
      location: [...new Set(workspace.bindings.map(binding => nodeNames.get(binding.node_id) ?? binding.node_id))].join(', '),
      status: '', capabilities: [], details: workspace.bindings.map(binding => binding.alias + ' → ' + binding.resource_id),
    });
  }
  for (const service of center.services) {
    result.push({
      key: 'service/' + service.id, id: service.id, name: service.id,
      kind: t('devicesPage.resources.service'), location: nodeNames.get(service.node_id) ?? service.node_id,
      status: t(healthLabels[service.health]), capabilities: [], details: service.dependencies,
    });
  }
  return result.sort((left, right) => left.name.localeCompare(right.name) || left.key.localeCompare(right.key));
}

export interface ResourceCatalogState {
  query: string;
  expanded: Set<string>;
}

export function renderResourceCatalog(
  center: FabricResourceCenter,
  state: ResourceCatalogState,
  ask: (resource: { id: string; name: string }) => void,
): HTMLElement {
  const section = el('section', 'resource-catalog');
  section.setAttribute('aria-label', t('devicesPage.resources.inventory'));
  const field = createField({ label: t('devicesPage.resources.search'), value: state.query, size: 'sm' });
  const input = field.control as HTMLInputElement;
  input.type = 'search';
  input.dataset.focusKey = 'resource-search';
  const list = el('div', 'resource-catalog__list');
  const all = rows(center);

  function update(): void {
    const query = state.query.trim().toLocaleLowerCase();
    const matches = all.filter(row => [row.name, row.id, row.kind, row.location, ...row.capabilities]
      .some(value => value.toLocaleLowerCase().includes(query)));
    const items = matches.map(row => {
      const item = el('details', 'resource-catalog__item');
      item.open = state.expanded.has(row.key);
      item.addEventListener('toggle', () => {
        if (!item.isConnected) return;
        if (item.open) state.expanded.add(row.key);
        else state.expanded.delete(row.key);
      });
      const summary = createDisclosureSummary(document, row.name);
      summary.classList.add('resource-catalog__summary');
      summary.dataset.focusKey = 'resource:' + row.key;
      const meta = el('span', 'resource-catalog__meta', [row.kind, row.location, row.status].filter(Boolean).join(' · '));
      summary.append(meta);
      const detail = el('div', 'resource-catalog__detail');
      if (row.capabilities.length) detail.append(el('p', '', row.capabilities.join(', ')));
      if (row.details.length) {
        const details = el('ul', 'resource-catalog__facts');
        details.append(...row.details.map(value => el('li', '', value)));
        detail.append(details);
      }
      const action = createButton({
        label: t('devicesPage.resources.openInChat'), variant: 'secondary', size: 'sm',
        onClick: () => ask(row),
      });
      action.dataset.focusKey = 'ask-resource:' + row.key;
      detail.append(action);
      item.append(summary, detail);
      return item;
    });
    list.replaceChildren(...items);
    if (!items.length) {
      const empty = el('p', 'resource-catalog__empty', t(query ? 'devicesPage.resources.noMatches' : 'devicesPage.resources.empty'));
      empty.setAttribute('role', 'status');
      list.append(empty);
    }
  }

  input.addEventListener('input', () => { state.query = input.value; update(); });
  update();
  section.append(field.el, list);
  return section;
}
