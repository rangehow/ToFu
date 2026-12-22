/** Searchable resource inventory, backed by the Fabric snapshot in DevicesStore. */
import { t } from '../../i18n';
import { createButton, createDisclosureSummary, createField } from '../../ui';
import { el } from './dom';
import { reachabilityBadgeClass, reachabilityLabel } from './labels';
import type { OpenResourceRouteCheck } from './resource_network_route';
import type { OpenResourceObservations } from './resource_observations';
import type {
  CommandAccessPrerequisiteRequest, CommandAccessReviewRequest, DiscoveredResourceReview, FabricNetworkResource, FabricNetworkResourceAccess,
  FabricNetworkResourceProvider, FabricResourceCenter, FabricResourceSummary, FabricWorkspaceSummary, ResourceChangeRequest, WorkspaceMoveReviewRequest,
} from './model';

type WebShareReview = Extract<ResourceChangeRequest, {
  operation: 'share_public_page' | 'share_public_site';
}>;
export type ResourceCatalogReview = CommandAccessPrerequisiteRequest | DiscoveredResourceReview | WebShareReview
  | CommandAccessReviewRequest | WorkspaceMoveReviewRequest | Extract<ResourceChangeRequest, {
  operation: 'set_public_web_audience' | 'revoke_public_page' | 'revoke_public_site';
}>;

export type OpenWorkspaceMoveCheck = (workspace: FabricWorkspaceSummary, address: string | undefined, focusKey: string) => void;

export interface ResourceCatalogSelection {
  id: string;
  name: string;
  address?: string;
  customPrompt?: string;
  registration?: { kind: 'service' } | { kind: 'workspace'; node: string };
}

export function resourceChatPrompt(resource?: ResourceCatalogSelection): string {
  const add = t('devicesPage.resources.chatAdd').trim();
  if (!resource) return add;
  if (resource.customPrompt) return resource.customPrompt;
  if (resource.registration?.kind === 'workspace') {
    return [add, `${t('devicesPage.change.registerWorkspace')} · ${resource.id}`,
      `${t('devicesPage.drawer.colDevice')} · ${resource.registration.node}`].join('\n');
  }
  if (resource.registration?.kind === 'service') {
    return `${add}\n${resource.address ?? resource.id}`;
  }
  if (resource.address && !resource.address.startsWith('tofu://workspace/')) {
    return t('devicesPage.resources.chatAboutAddress', { address: resource.address });
  }
  return t('devicesPage.resources.chatAbout', { name: resource.name, id: resource.address ?? resource.id });
}

interface ResourceRow extends ResourceCatalogSelection {
  key: string;
  kind: string;
  location: string;
  status: string;
  capabilities: readonly string[];
  details: readonly string[];
  bindings?: readonly string[];
  workspace?: FabricWorkspaceSummary;
  observationNode?: string;
  providers?: readonly (FabricNetworkResourceProvider & { name: string; reviewable?: boolean })[];
  review?: DiscoveredResourceReview;
  webShare?: { scope: 'page' | 'site'; home: boolean; paired: boolean };
}

const networkKindLabels = {
  public_page: 'devicesPage.resources.publicPage',
  public_site: 'devicesPage.resources.publicSite',
  service: 'devicesPage.resources.service',
} as const satisfies Record<FabricNetworkResource['kind'], string>;

const accessLabels = {
  home_web_read: 'devicesPage.resources.homeWebRead',
  paired_web_read: 'devicesPage.resources.pairedWebRead',
  home_command_tcp: 'devicesPage.resources.homeCommandTcp',
  paired_tcp: 'devicesPage.resources.pairedTcp',
} as const satisfies Record<FabricNetworkResourceAccess, string>;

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
  const connected = new Set(center.nodes.filter(node => node.online).map(node => node.id));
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
        observationNode: node.id,
      });
    }
  }
  for (const workspace of center.workspaces) {
    const binding = workspace.bindings.find(item => item.primary)
      ?? (workspace.bindings.length === 1 ? workspace.bindings[0] : undefined);
    result.push({
      key: 'workspace/' + workspace.id, id: workspace.id, name: workspace.name,
      ...(binding?.uri && { address: binding.uri }),
      kind: t('devicesPage.fabric.tab.workspaces'),
      location: [...new Set(workspace.bindings.map(binding => nodeNames.get(binding.node_id) ?? binding.node_id))].join(', '),
      status: '', capabilities: [],
      details: workspace.bindings.map(item => item.uri ?? (item.alias + ' → ' + item.resource_id)),
      bindings: workspace.bindings.flatMap(item => item.uri ? [item.uri] : []),
      workspace,
    });
  }
  for (const service of center.services) {
    result.push({
      key: 'service/' + service.id, id: service.id, name: service.id,
      kind: t('devicesPage.resources.service'), location: nodeNames.get(service.node_id) ?? service.node_id,
      status: t(healthLabels[service.health]), capabilities: [], details: service.dependencies,
    });
  }
  for (const root of center.discovered?.workspaces ?? []) {
    result.push({
      key: 'offered-workspace/' + root.node_id + '/' + root.directory_id, id: root.directory_id,
      name: root.name, kind: t(kindLabels.workspace), location: nodeNames.get(root.node_id) ?? root.node_id,
      status: t('devicesPage.fabric.discovered'), capabilities: [], details: [],
      registration: { kind: 'workspace', node: root.node_id },
      review: { operation: 'register_workspace', paired_workspace: { node: root.node_id, directory_id: root.directory_id } },
    });
  }
  const namedOffers = new Map((center.discovered?.services ?? []).map(offer => [offer.id, offer]));
  const approvedAssets = center.network_resources ?? [];
  const approvedNames = new Set(approvedAssets.filter(asset => asset.kind === 'service').map(asset => asset.id));
  const assets: FabricNetworkResource[] = [
    ...approvedAssets,
    ...[...namedOffers.values()].filter(offer => !approvedNames.has(offer.id)).map(offer => ({
      id: offer.id, address: offer.address, name: offer.id, kind: 'service' as const,
      access: [], follows_delegation: false,
    })),
  ];
  for (const asset of assets) {
    const providers: NonNullable<ResourceRow['providers']>[number][] = (asset.providers ?? []).map(provider => ({
      ...provider, name: nodeNames.get(provider.node_id) ?? provider.node_id,
    }));
    const approvedRoutes = new Set(providers.map(provider => provider.node_id + '/' + provider.protocol));
    const online = new Set(providers.filter(provider => provider.online).map(provider => provider.node_id)).size;
    const offered = asset.kind === 'service' ? namedOffers.get(asset.id) : undefined;
    for (const provider of offered?.providers ?? []) {
      if (approvedRoutes.has(provider.node_id + '/' + provider.protocol)) continue;
      providers.push({
        ...provider, name: nodeNames.get(provider.node_id) ?? provider.node_id,
        online: connected.has(provider.node_id), reachability: 'unknown', access: [],
      });
    }
    const needsReview = asset.kind === 'service' && asset.access.length === 0;
    let status = t('devicesPage.resources.offline');
    if (needsReview) {
      status = t('devicesPage.fabric.discovered');
    } else if (online) {
      status = t('devicesPage.resources.onlineProviders', { n: String(online) });
    } else if (asset.follows_delegation) {
      status = t('devicesPage.fabric.waitingForDelegatedProvider');
    }
    result.push({
      key: 'network/' + asset.kind + '/' + asset.id, id: asset.id, name: asset.name, address: asset.address,
      kind: t(networkKindLabels[asset.kind]), location: '', status,
      capabilities: asset.access.map(access => t(accessLabels[access])), details: [], providers,
      ...(asset.kind !== 'service' && { webShare: {
        scope: asset.kind === 'public_site' ? 'site' : 'page',
        home: asset.access.includes('home_web_read'),
        paired: asset.access.includes('paired_web_read'),
      } }),
      ...(needsReview && { registration: { kind: 'service' } }),
      ...(needsReview && offered?.reviewable && { review: { operation: 'share_named_service', service_id: asset.address } }),
    });
  }
  return result.sort((left, right) => left.name.localeCompare(right.name) || left.key.localeCompare(right.key));
}

/** Recognize a complete address in search. The review API admits and canonicalizes the target. */
function webAddress(value: string): URL | undefined {
  const authority = /^https?:\/\/([^/\\?#\s]+)/i.exec(value)?.[1];
  if (!authority || authority.includes('@') || /[\s\\?#\p{Cc}]/u.test(value)) return;
  try {
    return new URL(value);
  } catch {
    return;
  }
}

export interface ResourceCatalogState {
  query: string;
  expanded: Set<string>;
  reviewing?: string;
}

export function renderResourceCatalog(
  center: FabricResourceCenter,
  state: ResourceCatalogState,
  ask: (resource: ResourceCatalogSelection) => void,
  review?: (request: ResourceCatalogReview, focusKey: string) => void,
  observe?: OpenResourceObservations,
  checkRoute?: OpenResourceRouteCheck,
  checkMove?: OpenWorkspaceMoveCheck,
): HTMLElement {
  const section = el('section', 'resource-catalog');
  section.setAttribute('aria-label', t('devicesPage.resources.inventory'));
  const field = createField({ label: t('devicesPage.resources.search'), value: state.query, size: 'sm' });
  const input = field.control as HTMLInputElement;
  input.type = 'search';
  if (review) input.placeholder = t('devicesPage.resources.searchOrPaste');
  input.dataset.focusKey = 'resource-search';
  const list = el('div', 'resource-catalog__list');
  const all = rows(center);
  const reviewButton = (request: ResourceCatalogReview, key: string, subject: string,
    label = t('devicesPage.change.review')) => {
    const button = createButton({
      label, variant: 'secondary', size: 'sm',
      onClick: () => { if (!state.reviewing) review?.(request, key); },
    });
    button.dataset.focusKey = key;
    button.setAttribute('aria-label', `${label} · ${subject}`);
    if (state.reviewing) button.setAttribute('aria-disabled', 'true');
    if (state.reviewing === key) button.setAttribute('aria-busy', 'true');
    return button;
  };

  function update(): void {
    const entered = state.query.trim();
    const query = entered.toLocaleLowerCase();
    const web = webAddress(entered);
    const site = web && `${web.origin}/`;
    const coversWebAddress = (row: ResourceRow) => !!web && (
      (row.webShare?.scope === 'page' && row.address === web.href)
      || (row.webShare?.scope === 'site' && row.address === site)
    );
    const matches = all.filter(row => coversWebAddress(row) || [
      row.name, row.id, row.kind, row.location, row.address ?? '', ...row.capabilities, ...row.details,
      ...(row.workspace?.requirements?.runtimes ?? []),
      ...Object.entries(row.workspace?.requirements?.services ?? {}).flat(),
      ...(row.providers ?? []).flatMap(provider => [provider.name, provider.node_id, provider.protocol]),
    ].some(value => value.toLocaleLowerCase().includes(query)));
    const items: HTMLElement[] = matches.map(row => {
      const exactBinding = row.bindings?.find(binding => binding === entered);
      const address = exactBinding ?? row.address;
      const chatAddress = coversWebAddress(row) ? web?.href : address;
      const facts = row.details.filter(value => value !== address);
      const item = el('details', 'resource-catalog__item');
      item.open = state.expanded.has(row.key);
      item.addEventListener('toggle', () => {
        if (!item.isConnected) return;
        if (item.open) state.expanded.add(row.key);
        else state.expanded.delete(row.key);
      });
      const summary = createDisclosureSummary(document);
      summary.classList.add('resource-catalog__summary');
      summary.dataset.focusKey = 'resource:' + row.key;
      const meta = el('span', 'resource-catalog__meta', [row.kind, row.location, row.status].filter(Boolean).join(' · '));
      summary.append(el('span', 'resource-catalog__name', row.name), meta);
      const detail = el('div', 'resource-catalog__detail');
      const reviewProviders = review && !row.review && row.registration?.kind === 'service';
      if (address && address !== row.name) detail.append(el('code', 'resource-catalog__address', address));
      if (row.capabilities.length) detail.append(el('p', '', row.capabilities.join(', ')));
      if (facts.length) {
        const details = el('ul', 'resource-catalog__facts');
        details.append(...facts.map(value => el('li', '', value)));
        detail.append(details);
      }
      const runtimes = row.workspace?.requirements?.runtimes ?? [];
      const services = Object.entries(row.workspace?.requirements?.services ?? {});
      if (runtimes.length || services.length) {
        const dependencies = el('dl', 'resource-workspace-facts');
        if (runtimes.length) dependencies.append(
          el('dt', '', t('devicesPage.fabric.runtimes')), el('dd', '', runtimes.join(', ')),
        );
        if (services.length) {
          const list = el('dd', 'ui-stack');
          for (const [name, url] of services) {
            list.append(el('code', 'resource-catalog__address', `${name} → ${url}`));
          }
          dependencies.append(el('dt', '', t('devicesPage.fabric.metric.services')), list);
        }
        detail.append(dependencies);
      }
      if (row.providers?.length) {
        const routes = el('ul', 'resource-catalog__routes');
        for (const provider of row.providers) {
          const route = el('li', 'resource-catalog__route');
          const state = provider.online && !provider.access.length
            ? el('span', 'ui-badge', t('devicesPage.fabric.discovered'))
            : provider.online
            ? el('span', reachabilityBadgeClass(provider.reachability), reachabilityLabel(provider.reachability))
            : el('span', 'ui-badge', t('devicesPage.resources.offline'));
          route.append(
            el('strong', '', provider.name),
            el('span', '', provider.protocol.toUpperCase()),
            state,
          );
          if (provider.access.length && provider.access.length !== row.capabilities.length) {
            route.append(el('span', '', provider.access.map(access => {
              const labelKey = accessLabels[access];
              return labelKey ? t(labelKey) : String(access);
            }).join(', ')));
          }
          if (reviewProviders && provider.reviewable) {
            route.append(reviewButton({
              operation: 'share_named_service', service_id: address ?? row.id,
              offer: { node_id: provider.node_id, protocol: provider.protocol },
            }, `review-resource:${row.key}:${provider.node_id}:${provider.protocol}`,
              `${row.name} · ${provider.name} · ${provider.protocol.toUpperCase()}`));
          }
          routes.append(route);
        }
        detail.append(routes);
      }
      const resourceActions = el('div', 'ui-row ui-row--wrap');
      if (review && row.review) {
        resourceActions.append(reviewButton(row.review, 'review-resource:' + row.key, row.name));
      } else if (!reviewProviders || !row.providers?.length || row.providers.some(provider => !provider.reviewable)) {
        const action = createButton({
          label: t('devicesPage.resources.openInChat'), variant: 'secondary', size: 'sm',
          onClick: () => ask({
            id: row.id, name: row.name,
            ...(chatAddress && { address: chatAddress }),
            ...(row.registration && { registration: row.registration }),
          }),
        });
        action.dataset.focusKey = 'ask-resource:' + row.key;
        resourceActions.append(action);
      }
      if (checkRoute && row.providers && chatAddress) {
        const key = 'check-resource-route:' + row.key;
        const button = createButton({
          label: t('devicesPage.resources.checkRoute'), variant: 'secondary', size: 'sm',
          onClick: () => checkRoute({ id: row.id, name: row.name, address: chatAddress }, key),
        });
        button.dataset.focusKey = key;
        resourceActions.append(button);
      }
      const workspace = row.workspace;
      if (checkMove && workspace?.bindings.some(binding =>
        binding.mode === 'read_write' && binding.uri && (!exactBinding || binding.uri === exactBinding))) {
        const key = 'check-workspace-move:' + row.key;
        const button = createButton({
          label: t('devicesPage.resources.checkMove'), variant: 'secondary', size: 'sm',
          onClick: () => checkMove(workspace, address, key),
        });
        button.dataset.focusKey = key;
        resourceActions.append(button);
      }
      if (review && address && row.webShare) {
        const { scope, home, paired } = row.webShare;
        if (home) {
          resourceActions.append(reviewButton({
            operation: 'set_public_web_audience', endpoint: address, scope, paired_nodes: !paired,
          }, 'review-resource:audience:' + row.key, address,
          t(paired ? 'devicesPage.change.limitWebToHome' : 'devicesPage.change.allowPairedWeb')));
        }
        const operation = scope === 'site' ? 'revoke_public_site' : 'revoke_public_page';
        resourceActions.append(reviewButton({ operation, endpoint: address }, 'review-resource:revoke:' + row.key, address,
          t(scope === 'site' ? 'devicesPage.change.revokePublicSite' : 'devicesPage.change.revokePublicPage')));
      }
      if (resourceActions.childElementCount) detail.append(resourceActions);
      if (observe && (row.observationNode || row.bindings?.length)) {
        const targets = row.observationNode
          ? [{ scope: { node: row.observationNode }, subject: row.location }]
          : (row.bindings?.includes(entered) ? [entered] : row.bindings ?? [])
            .map(binding => ({ scope: { workspace: binding }, subject: binding }));
        const actions = el('div', 'ui-row ui-row--wrap');
        for (const { scope, subject } of targets) {
          const label = t('devicesPage.observations.open');
          const key = 'observe:' + row.key + ':' + subject;
          const button = createButton({
            label: targets.length === 1 ? label : t('devicesPage.observations.openBinding', { binding: subject }),
            variant: 'secondary', size: 'sm', wrap: true,
            onClick: () => observe(scope, key),
          });
          button.dataset.focusKey = key;
          button.setAttribute('aria-label', t('devicesPage.observations.openBinding', { binding: subject }));
          actions.append(button);
        }
        detail.append(actions);
      }
      item.append(summary, detail);
      return item;
    });
    if (review && web && site && !matches.some(coversWebAddress)) {
      const newShares: WebShareReview[] = [
        { operation: 'share_public_site', endpoint: site, paired_nodes: true, follow_delegated_providers: true },
      ];
      if (web.href !== site) {
        newShares.unshift({
          operation: 'share_public_page', endpoint: web.href, paired_nodes: true, follow_delegated_providers: true,
        });
      }
      items.unshift(...newShares.map(request => {
        const row = el('div', 'resource-catalog__item resource-catalog__web-review');
        const label = t(request.operation === 'share_public_page'
          ? 'devicesPage.change.sharePublicPage' : 'devicesPage.change.sharePublicSite');
        const key = `review-resource:${request.operation}:${request.endpoint}`;
        row.append(el('code', 'resource-catalog__address', request.endpoint),
          reviewButton(request, key, request.endpoint, label));
        return row;
      }));
    }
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
