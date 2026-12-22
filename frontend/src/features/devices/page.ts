/** Devices page: three answer cards (where this Tofu lives, which devices are usable now, what needs the
 * owner), the fleet grouped by kind with plain-language capability sentences, and the topology explainer.
 * Detail and onboarding open as a drawer and a wizard over the list.
 *
 * Inventory follows the shared store. Scoped observation reads happen on demand and are canceled when
 * their dialog closes. Stable control keys let focus survive an update. Entry point: mountDevicesPage. Dependencies: the devices store, ui kit, i18n.
 */
import { t } from '../../i18n';
import {
  createAlert, createButton, createDisclosureSummary, createDropdown, createEmptyState, createSpinner,
} from '../../ui';
import { clockTime, el, fullTime, svg } from './dom';
import {
  ageLabel, capabilityReasonLabel, deviceDisplayName, kindGroupHint, kindGroupLabel, kindShortLabel,
  roleLabel, stateLabel, tierLabel,
} from './labels';
import type { DevicesSnapshot, DevicesStore } from './live';
import {
  KIND_ORDER, capabilityAvailability, summarizeFleet, type DeviceKind, type DeviceRow,
  type FleetSources,
} from './model';
import { renderTopology } from './topology';
import {
  renderResourceCatalog, type OpenWorkspaceMoveCheck, type ResourceCatalogReview, type ResourceCatalogSelection, type ResourceCatalogState,
} from './resource_catalog';
import { openResourceRouteCheck, type OpenResourceRouteCheck } from './resource_network_route';
import { openWorkspaceMoveCheck, type WorkspaceMoveContinuation } from './resource_workspace_move';
import { openResourceObservations, type OpenResourceObservations } from './resource_observations';
import { createFabricPanelState, renderFabricPanel } from './fabric_panel';
import { isValidHubSnapshot } from './hub-model';
import { relayStatusText, subscribeRelay, type RelayState } from './relay';
import { mountResourceHubSurface, type ResourceHubController } from '../../surfaces/resource-hub';

export interface DevicesPagePorts {
  backToChat(): void;
  openDevice(key: string): void;
  openColab?(): void;
  openGdrive?(): void;
  openRemoteAccess?(): void;
  openResourceChange?(id: string): void;
  prepareResourceReview?(request: ResourceCatalogReview, focusKey: string, resumeAfterApply?: () => void): Promise<void>;
  openWizard(confirmNodeId: string | undefined, focusKey: string): void;
  openSettingsTab?(tab: string): void;
  ensureRelay(): void;
  askResources?(resource?: ResourceCatalogSelection): void;
  now?(): number;
}

export interface DevicesPage {
  root: HTMLElement;
  focus(key: string): void;
  dispose(): void;
}

function sourceName(key: keyof FleetSources): string {
  switch (key) {
    case 'nodes': return t('devicesPage.source.nodes');
    case 'permissions': return t('devicesPage.source.permissions');
    case 'defaults': return t('devicesPage.source.defaults');
    case 'browsers': return t('devicesPage.source.browsers');
    case 'waits': return t('devicesPage.source.waits');
    case 'home': return t('devicesPage.source.home');
    case 'fabric': return t('devicesPage.fabric.title');
    case 'hub': return t('devicesPage.hub.title');
    default: return String(key ?? '');
  }
}

const DEVICE_ICONS: Record<DeviceKind, string> = {
  self: 'M3 10l9-7 9 7v10H3z M9 20v-6h6v6',
  computer: 'M3 4h18v12H3z M8 20h8 M12 16v4',
  server: 'M3 4h18v6H3z M3 14h18v6H3z M7 7h.01 M7 17h.01',
  browser: 'M3 4h18v16H3z M3 9h18 M7 6.5h.01',
};

function glyph(path: string): SVGSVGElement {
  const icon = svg('svg', { viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor',
    'stroke-width': 1.75, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true' }, 'devices-glyph');
  icon.append(svg('path', { d: path }));
  return icon;
}

function deviceIcon(kind: DeviceKind): HTMLElement {
  const wrap = el('span', `devices-icon devices-icon--${kind}`);
  wrap.append(glyph(DEVICE_ICONS[kind] ?? DEVICE_ICONS.computer));
  return wrap;
}

function statusDot(row: DeviceRow, stale: boolean): HTMLElement {
  const dot = el('span', `devices-dot devices-dot--${stale ? 'stale' : row.state}`);
  dot.setAttribute('aria-hidden', 'true');
  return dot;
}

/** One sentence a non-engineer can act on; technical switches stay in Details. */
export function capabilityLine(row: DeviceRow): HTMLElement {
  const box = el('div', 'devices-abilities');
  if (row.kind === 'self') return box;
  if (row.state !== 'online') {
    const reason = row.state === 'offline' ? 'devicesPage.abilities.offline'
      : row.state === 'never' ? 'devicesPage.abilities.never'
        : row.state === 'pending' ? 'devicesPage.abilities.pending' : 'devicesPage.abilities.conflict';
    box.append(el('span', 'devices-abilities__note', t(reason)));
    return box;
  }
  const separator = t('devicesPage.abilities.separator');
  if (row.kind === 'browser') {
    const items = [t('devicesPage.chip.readPages')];
    if (row.capabilities.some(cap => cap === 'click' || cap === 'fill')) {
      items.push(t('devicesPage.chip.actPages'));
    }
    box.append(el('span', 'devices-abilities__on', t('devicesPage.abilities.can', { items: items.join(separator) })));
    return box;
  }
  const { on, off } = capabilityAvailability(row);
  if (on.length) {
    box.append(el('span', 'devices-abilities__on', t('devicesPage.abilities.can', {
      items: on.map(tier => tierLabel(tier)).join(separator),
    })));
  }
  if (off.length) {
    const items = off.map(({ tier, reason }) => t('devicesPage.abilities.withReason', {
      capability: tierLabel(tier), reason: capabilityReasonLabel(reason),
    })).join(separator);
    box.append(el('span', 'devices-abilities__off', t('devicesPage.abilities.off', { items })));
  }
  return box;
}

export function statusCell(row: DeviceRow, now: number, stale: boolean): HTMLElement {
  const cell = el('div', 'devices-status');
  const main = el('div', `devices-status__main devices-status__main--${stale ? 'stale' : row.state}`);
  const label = row.kind === 'self' ? t('devicesPage.state.home') : stateLabel(row.state);
  main.append(statusDot(row, stale), el('span', '', (stale ? `${t('devicesPage.status.lastKnown')}: ` : '') + label));
  cell.append(main);
  const details: string[] = [];
  if (row.state === 'offline' && row.lastSeenMs !== null) {
    details.push(t('devicesPage.status.lastSeen', { age: ageLabel(row.lastSeenMs, now) }));
    cell.title = fullTime(row.lastSeenMs);
  }
  if (row.state === 'conflict') details.push(t('devicesPage.status.conflictHint'));
  if (row.state === 'pending' && row.fingerprint) {
    details.push(t('devicesPage.status.fingerprint', { fingerprint: row.fingerprint }));
  }
  if (row.running > 0) details.push(t('devicesPage.status.running', { count: String(row.running) }));
  if (row.waiting > 0) details.push(t('devicesPage.status.waiting', { count: String(row.waiting) }));
  if (details.length) cell.append(el('div', 'devices-muted', details.join(' · ')));
  return cell;
}

export function mountDevicesPage(root: HTMLElement, store: DevicesStore, ports: DevicesPagePorts): DevicesPage {
  const now = ports.now || (() => Date.now());
  let filter: DeviceKind | 'all' = 'all';
  let relay: RelayState = 'idle';
  let dismissedRestart: number | null = null;
  let closeFilter: (() => void) | undefined;
  let disposed = false;
  const fabricState = createFabricPanelState();
  const catalogState: ResourceCatalogState = { query: '', expanded: new Set() };

  const page = el('section', 'devices-page');
  page.setAttribute('aria-labelledby', 'devicesPageTitle');
  const hubHost = el('div', 'rh-host');
  const hubWorkbench = el('div', 'rh-workbench');
  let hubController: ResourceHubController | null = null;
  let mode: 'legacy' | 'hub' = 'legacy';
  root.replaceChildren(page);

  const focus = (key: string) => {
    if (mode === 'hub' && hubController) {
      const target = root.querySelector<HTMLElement>(`[data-focus-key="${CSS.escape(key)}"]`);
      if (target) { target.focus({ preventScroll: true }); return; }
      hubController.focus(key);
      return;
    }
    const target = page.querySelector<HTMLElement>(`[data-focus-key="${CSS.escape(key)}"]`);
    const search = (key.startsWith('review-resource:') || key.startsWith('check-workspace-move:'))
      ? page.querySelector<HTMLElement>('[data-focus-key="resource-search"]') : null;
    (target ?? search ?? page.querySelector<HTMLElement>('[data-focus-key="back"]'))?.focus({ preventScroll: true });
  };

  let closePreflight: (() => void) | undefined;
  const loadNetworkRoute = store.client.resourceNetworkRoute;
  const loadWorkspaceMove = store.client.resourceWorkspaceMove;

  const openPreflight = (focusKey: string, mount: (closed: () => void) => () => void) => {
    if (disposed) return;
    closePreflight?.();
    const close = mount(() => {
      if (closePreflight !== close) return;
      closePreflight = undefined;
      if (!disposed) focus(focusKey);
    });
    closePreflight = close;
  };

  let closeObservations: (() => void) | undefined;
  const loadObservations = store.client.resourceObservations;
  const observe: OpenResourceObservations | undefined = loadObservations && ((scope, focusKey) => {
    closeObservations?.();
    const close = openResourceObservations(loadObservations, scope, () => {
      if (closeObservations !== close) return;
      closeObservations = undefined;
      if (!disposed) focus(focusKey);
    });
    closeObservations = close;
  });

  const prepareReview = async (request: ResourceCatalogReview, focusKey: string, resumeAfterApply?: () => void) => {
    const prepare = ports.prepareResourceReview;
    if (disposed || catalogState.reviewing || !prepare) return;
    catalogState.reviewing = focusKey;
    render(store.snapshot());
    try {
      await prepare(request, focusKey, resumeAfterApply);
    } finally {
      delete catalogState.reviewing;
      if (!disposed) render(store.snapshot());
    }
  };

  const render = (snapshot: DevicesSnapshot) => {
    const hasHub = snapshot.sources?.hub?.state === 'ok' && isValidHubSnapshot(snapshot.sources.hub.value);
    const source = snapshot.sources?.fabric;
    const fabric = source?.state === 'ok' ? source.value : undefined;
    const center = fabric?.resource_center;
    const ask = ports.askResources;

    if (hasHub) {
      if (mode !== 'hub') {
        mode = 'hub';
        root.replaceChildren(hubHost, hubWorkbench);
        hubController = mountResourceHubSurface(hubHost, {
          store,
          backToChat: ports.backToChat,
          openDevice: ports.openDevice,
          openColab: ports.openColab,
          openGdrive: ports.openGdrive,
          openRemoteAccess: ports.openRemoteAccess,
          openWizard: ports.openWizard,
          openSettingsTab: ports.openSettingsTab,
          observeNode: observe ? (nodeId, key) => observe({ node: nodeId }, key) : undefined,
          askResources: ports.askResources,
        });
      }
      const advancedOpen = hubWorkbench.querySelector<HTMLDetailsElement>('.rh-advanced')?.open ?? false;
      closeFilter?.();
      closeFilter = undefined;

      const workbenchNodes: HTMLElement[] = [];
      const alerts = snapshot.disconnected || snapshot.staleSources.length ? banners(snapshot) : [];
      workbenchNodes.push(...alerts);

      if (fabric?.available && center && ask) {
        const review = fabric.can_manage && fabric.change_drafts && ports.prepareResourceReview ? prepareReview : undefined;
        const checkRoute: OpenResourceRouteCheck | undefined = loadNetworkRoute && ((resource, key) => {
          const address = resource.address;
          if (!address) return;
          const open = (workspace?: string) => openPreflight(key, closed => openResourceRouteCheck(
            loadNetworkRoute, center, { ...resource, address }, closed,
            review ? (request, src) => void review(request, key, () => open(src)) : undefined, workspace,
          ));
          open();
        });
        const checkMove: OpenWorkspaceMoveCheck | undefined = loadWorkspaceMove && ((workspace, address, key) => {
          const open = (continuation?: WorkspaceMoveContinuation) => openPreflight(key, closed => openWorkspaceMoveCheck(
            loadWorkspaceMove, workspace, address, center.nodes, closed,
            review ? (request, next) => void review(request, key, next ? () => open(next) : undefined) : undefined,
            continuation,
          ));
          open();
        });
        const advanced = el('details', 'rh-advanced resource-catalog-disclosure');
        const summary = createDisclosureSummary(document, t('devicesPage.hub.fabricCatalog'));
        summary.classList.add('rh-advanced__summary');
        const body = el('div', 'rh-advanced__body');
        const syncAdvancedBody = () => {
          if (!advanced.open) {
            body.replaceChildren();
            return;
          }
          if (body.childElementCount) return;
          const catalogSection = el('section', 'rh-advanced__section');
          catalogSection.append(
            renderResourceCatalog(center, catalogState, ask, review, observe, checkRoute, checkMove),
          );
          body.append(catalogSection);
          const panel = renderFabricPanel(
            fabric, store, fabricState, () => render(store.snapshot()), ports.openResourceChange, observe,
          );
          if (panel) {
            const topologySection = el('section', 'rh-advanced__section');
            topologySection.append(
              el('h3', 'rh-advanced__heading', t('devicesPage.resources.topology')),
              panel,
            );
            body.append(topologySection);
          }
        };
        advanced.append(summary, body);
        advanced.open = advancedOpen;
        syncAdvancedBody();
        advanced.addEventListener('toggle', syncAdvancedBody);
        workbenchNodes.push(advanced);
      }

      hubWorkbench.replaceChildren(...workbenchNodes);
      return;
    }

    if (mode !== 'legacy') {
      mode = 'legacy';
      hubController?.dispose();
      hubController = null;
      root.replaceChildren(page);
    }

    const active = document.activeElement;
    const focusOwner = page.contains(active) ? active?.closest<HTMLElement>('[data-focus-key], [data-filter]') : null;
    const focusKey = focusOwner?.hasAttribute('data-filter') ? 'filter' : focusOwner?.dataset.focusKey;
    const topologyOpen = page.querySelector<HTMLDetailsElement>('.devices-topology')?.open ?? false;
    closeFilter?.();
    closeFilter = undefined;
    const title = el('h1', 'devices-page__title', t('devicesPage.title'));
    title.id = 'devicesPageTitle';
    const heading = el('div', 'devices-page__heading');
    heading.append(title, el('p', 'devices-page__subtitle', t('devicesPage.subtitle')));
    const advancedOpen = page.querySelector<HTMLDetailsElement>('.resource-advanced')?.open ?? false;
    const connectionsOpen = page.querySelector<HTMLDetailsElement>('.resource-connections')?.open ?? false;
    const advanced = el('details', 'resource-advanced');
    advanced.open = advancedOpen;
    advanced.append(createDisclosureSummary(document, t('devicesPage.resources.topology')));
    const connections = el('details', 'resource-connections');
    connections.open = connectionsOpen;
    connections.append(createDisclosureSummary(document, t('devicesPage.resources.connections')));
    const pair = createButton({ label: t('devicesPage.wizard.title'), variant: 'secondary',
      onClick: () => ports.openWizard(undefined, 'pair-node') });
    pair.dataset.focusKey = 'pair-node';
    if (fabric?.available && center && ask) {
      const panel = renderFabricPanel(fabric, store, fabricState, () => render(store.snapshot()), ports.openResourceChange, observe);
      if (panel) advanced.append(panel);
      connections.append(pair, ...banners(snapshot), fleetSection(snapshot));
      const selection = active instanceof HTMLInputElement && focusKey === 'resource-search'
        ? [active.selectionStart, active.selectionEnd] as const : null;
      const alerts = snapshot.disconnected || snapshot.staleSources.includes('fabric') ? banners(snapshot) : [];
      const review = fabric.can_manage && fabric.change_drafts && ports.prepareResourceReview ? prepareReview : undefined;
      const checkRoute: OpenResourceRouteCheck | undefined = loadNetworkRoute && ((resource, focusKey) => {
        const address = resource.address;
        if (!address) return;
        const open = (workspace?: string) => openPreflight(focusKey, closed => openResourceRouteCheck(
          loadNetworkRoute, center, { ...resource, address }, closed,
          review ? (request, source) => void review(request, focusKey, () => open(source)) : undefined, workspace,
        ));
        open();
      });
      const checkMove: OpenWorkspaceMoveCheck | undefined = loadWorkspaceMove && ((workspace, address, focusKey) => {
        const open = (continuation?: WorkspaceMoveContinuation) => openPreflight(focusKey, closed => openWorkspaceMoveCheck(
          loadWorkspaceMove, workspace, address, center.nodes, closed,
          review ? (request, next) => void review(request, focusKey, next ? () => open(next) : undefined) : undefined,
          continuation,
        ));
        open();
      });
      page.replaceChildren(nav(true, fabric.can_manage === true), heading, ...alerts,
        renderResourceCatalog(center, catalogState, ask, review, observe, checkRoute, checkMove), connections, advanced);
      if (focusKey) {
        focus(focusKey);
        const search = page.querySelector<HTMLInputElement>('[data-focus-key="resource-search"]');
        if (selection && search && selection[0] !== null && selection[1] !== null) {
          search.setSelectionRange(selection[0], selection[1]);
        }
      }
      return;
    }
    const fabricSection = fabric ? renderFabricPanel(fabric, store, fabricState, () => render(store.snapshot()), ports.openResourceChange) : null;
    const unavailable = source?.state === 'failed'
      ? [createAlert({ variant: 'warning', title: t('devicesPage.resources.unavailable') }).el] : [];
    page.replaceChildren(
      nav(false), heading, ...unavailable, ...banners(snapshot), overview(snapshot), fleetSection(snapshot),
      ...(fabricSection ? [fabricSection] : []), topology(snapshot, topologyOpen),
    );
    if (focusKey) focus(focusKey);
  };

  const nav = (catalog: boolean, canManage = false) => {
    const bar = el('header', 'devices-page__nav ui-toolbar ui-toolbar--between');
    const back = createButton({ label: t('topbar.backToChat'), variant: 'ghost', onClick: ports.backToChat });
    back.prepend(glyph('M19 12H5m7-7-7 7 7 7'));
    back.dataset.focusKey = 'back';
    const add = createButton({
      label: catalog ? t('devicesPage.add') : t('devicesPage.wizard.title'), variant: 'primary',
      onClick: () => {
        if (catalog && ports.askResources) ports.askResources();
        else ports.openWizard(undefined, 'add');
      },
    });
    add.prepend(glyph('M12 5v14M5 12h14'));
    add.dataset.focusKey = 'add';
    const actions = el('div', 'ui-row ui-row--wrap');
    if (canManage && ports.openColab) {
      const button = createButton({ label: 'Google Colab', variant: 'secondary', onClick: ports.openColab });
      button.dataset.focusKey = 'colab';
      actions.append(button);
    }
    actions.append(add);
    bar.append(back, actions);
    return bar;
  };

  const banners = (snapshot: DevicesSnapshot): HTMLElement[] => {
    const out: HTMLElement[] = [];
    if (snapshot.disconnected) {
      out.push(createAlert({
        variant: 'warning',
        title: snapshot.syncedAt
          ? t('devicesPage.banner.disconnected', { time: clockTime(snapshot.syncedAt) })
          : t('devicesPage.banner.disconnectedNever'),
      }).el);
    }
    if (snapshot.restartedAt && snapshot.restartedAt !== dismissedRestart) {
      const restartedAt = snapshot.restartedAt;
      out.push(createAlert({
        variant: 'info', dismissible: true, dismissLabel: t('devicesPage.dismiss'),
        title: t('devicesPage.banner.restarted', { time: clockTime(restartedAt) }),
        onDismiss: () => { dismissedRestart = restartedAt; },
      }).el);
    }
    if (snapshot.staleSources.length) {
      out.push(createAlert({
        variant: 'warning',
        title: t('devicesPage.banner.stale', { sources: snapshot.staleSources.map(sourceName).join(', ') }),
      }).el);
    }
    const sources = snapshot.sources;
    const failed = sources ? (Object.keys(sources) as Array<keyof FleetSources>)
      .filter(key => key !== 'fabric' && sources[key]?.state === 'failed') : [];
    if (failed.length) {
      const alert = createAlert({
        variant: 'error', title: t('devicesPage.banner.failed', { sources: failed.map(sourceName).join(', ') }),
      });
      const retry = createButton({ label: t('devicesPage.retry'), variant: 'secondary', size: 'sm',
        onClick: () => void store.refresh() });
      retry.dataset.focusKey = 'retry';
      alert.el.append(retry);
      out.push(alert.el);
    }
    if (sources?.permissions.state === 'absent' && sources.nodes.state === 'ok') {
      out.push(createAlert({ variant: 'info', title: t('devicesPage.absent.permissions') }).el);
    }
    return out;
  };

  const overview = (snapshot: DevicesSnapshot) => {
    const grid = el('div', 'devices-overview');
    grid.append(homeCard(snapshot), readyCard(snapshot), attentionCard(snapshot));
    return grid;
  };

  const homeCard = (snapshot: DevicesSnapshot) => {
    const card = el('section', 'ui-card ui-stack devices-home devices-summary devices-summary--home');
    card.setAttribute('aria-labelledby', 'devicesHomeTitle');
    const home = snapshot.sources?.home.state === 'ok' ? snapshot.sources.home.value : null;
    const self = snapshot.fleet?.rows.find(row => row.kind === 'self');
    if (self) card.dataset.deviceKey = self.key;
    const title = el('h2', 'devices-home__title', t('devicesPage.home.label'));
    title.id = 'devicesHomeTitle';
    const host = home?.host || window.location.host;
    const identity = el('div', 'devices-home__identity');
    identity.append(title, el('p', 'devices-home__host', host));
    const header = el('div', 'devices-home__header');
    header.append(deviceIcon('self'), identity);
    if (self) header.append(detailsButton(self));
    const meta = el('div', 'devices-home__meta ui-row ui-row--wrap');
    if (self) meta.append(statusCell(self, now(), snapshot.disconnected));
    if (home?.version) meta.append(el('span', '', t('devicesPage.home.version', { version: home.version })));
    if (home?.bootedAt) meta.append(el('span', '', t('devicesPage.home.uptime', { age: ageLabel(home.bootedAt, now()) })));
    card.append(header, el('p', 'devices-home__body devices-muted', t('devicesPage.home.body')));
    if (meta.childElementCount) card.append(meta);
    if (relay !== 'idle') {
      const line = el('p', `devices-home__relay devices-home__relay--${relay}`, relayStatusText(relay));
      line.setAttribute('role', 'status');
      card.append(line);
    }
    return card;
  };

  const readyCard = (snapshot: DevicesSnapshot) => {
    const card = el('section', 'ui-card ui-stack devices-summary devices-ready');
    card.setAttribute('aria-labelledby', 'devicesReadyTitle');
    const title = el('h2', 'devices-summary__title', t('devicesPage.ready.title'));
    title.id = 'devicesReadyTitle';
    card.append(title);
    const fleet = snapshot.fleet;
    if (!fleet) {
      card.append(el('p', 'devices-muted', t('devicesPage.loading')));
      return card;
    }
    const ready = fleet.rows.filter(row => row.kind !== 'self' && row.state === 'online');
    const count = el('p', 'devices-summary__count', t('devicesPage.ready.count', { count: String(ready.length) }));
    card.append(count);
    if (!ready.length) {
      card.append(el('p', 'devices-muted', t('devicesPage.ready.none')));
      return card;
    }
    const separator = t('devicesPage.abilities.separator');
    card.append(
      el('p', 'devices-summary__names', ready.map(deviceDisplayName).join(separator)),
      el('p', 'devices-muted', snapshot.disconnected
        ? t('devicesPage.ready.stale') : t('devicesPage.ready.body')),
    );
    return card;
  };

  const attentionCard = (snapshot: DevicesSnapshot) => {
    const card = el('section', 'ui-card ui-stack devices-summary devices-attention');
    card.setAttribute('aria-labelledby', 'devicesAttentionTitle');
    const title = el('h2', 'devices-summary__title', t('devicesPage.attention.title'));
    title.id = 'devicesAttentionTitle';
    card.append(title);
    if (!snapshot.fleet) {
      card.append(el('p', 'devices-muted', t('devicesPage.loading')));
      return card;
    }
    const items: HTMLElement[] = [];
    if (snapshot.disconnected) {
      items.push(el('p', 'devices-attention__item', t('devicesPage.attention.homeDown')));
    }
    const rows = snapshot.fleet?.rows.filter(row => row.kind !== 'self') ?? [];
    for (const row of rows) {
      const focusKey = `attention:${row.key}`;
      let label = '';
      if (row.state === 'pending') label = t('devicesPage.attention.pending', { name: deviceDisplayName(row) });
      else if (row.state === 'conflict') label = t('devicesPage.attention.conflict', { name: deviceDisplayName(row) });
      else if (row.state === 'offline' && row.waiting > 0) {
        label = t('devicesPage.attention.offlineWaiting', {
          name: deviceDisplayName(row), count: String(row.waiting),
        });
      } else if (row.state === 'online' && row.outdated) {
        label = t('devicesPage.attention.update', { name: deviceDisplayName(row) });
      }
      if (!label) continue;
      const nodeId = row.state === 'pending' ? row.nodeId : null;
      const button = createButton({ label, variant: 'ghost', size: 'sm',
        onClick: () => (nodeId ? ports.openWizard(nodeId, focusKey) : ports.openDevice(row.key)) });
      button.classList.add('devices-attention__item');
      button.append(glyph('m9 6 6 6-6 6'));
      button.dataset.focusKey = focusKey;
      items.push(button);
    }
    if (!items.length) card.append(el('p', 'devices-attention__none', t('devicesPage.attention.none')));
    else card.append(...items);
    return card;
  };

  const fleetSection = (snapshot: DevicesSnapshot) => {
    const section = el('section', 'devices-fleet');
    section.setAttribute('aria-labelledby', 'devicesFleetTitle');
    const fleet = snapshot.fleet;
    const heading = el('div', 'devices-fleet__header ui-row ui-row--between ui-row--wrap');
    const lead = el('div', 'devices-fleet__lead');
    const title = el('h2', '', t('devicesPage.fleet.label'));
    title.id = 'devicesFleetTitle';
    lead.append(title);
    heading.append(lead);
    section.append(heading);
    if (!fleet) {
      const loading = el('div', 'devices-loading ui-row');
      loading.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }), el('span', '', t('devicesPage.loading')));
      section.append(loading);
      return section;
    }
    const summary = summarizeFleet(fleet);
    if (!snapshot.disconnected && summary.total) {
      const counts = el('div', 'devices-fleet__counts ui-row ui-row--wrap');
      counts.append(el('span', 'ui-badge ui-badge--success',
        t('devicesPage.fleet.ready', { ready: String(summary.online), total: String(summary.total) })));
      if (summary.attention) counts.append(el('span', 'ui-badge ui-badge--warning',
        t('devicesPage.pill.attention', { count: String(summary.attention) })));
      lead.append(counts);
    }
    const groups = fleet.groups.filter(group => group.kind !== 'self');
    if (groups.length || filter !== 'all') heading.append(filterMenu());
    const filtered = groups.filter(group => filter === 'all' || group.kind === filter);
    if (!filtered.length) {
      const inventories: Array<'nodes' | 'browsers'> = filter === 'all' ? ['nodes', 'browsers']
        : [filter === 'browser' ? 'browsers' : 'nodes'];
      const unknown = inventories.filter(key => snapshot.sources?.[key].state !== 'ok');
      section.append(createEmptyState({ title: unknown.length
        ? t('devicesPage.banner.failed', { sources: unknown.map(sourceName).join(', ') })
        : t('devicesPage.empty.title'),
      description: !unknown.length && filter === 'all' ? t('devicesPage.empty.body') : undefined }));
      return section;
    }
    for (const group of filtered) {
      const label = el('h3', 'devices-group__title', kindGroupLabel(group.kind));
      label.id = `devicesGroup-${group.kind}`;
      label.append(el('span', 'devices-group__count', String(group.rows.length)));
      const list = el('ul', 'devices-group__list');
      list.setAttribute('aria-labelledby', label.id);
      for (const row of group.rows) list.append(fleetRow(row, snapshot.disconnected));
      const box = el('section', 'devices-group');
      const hint = kindGroupHint(group.kind);
      box.append(label, ...(hint ? [el('p', 'devices-group__hint', hint)] : []), list);
      section.append(box);
    }
    section.append(el('p', 'devices-muted devices-legend', t('devicesPage.legend')));
    return section;
  };

  const filterMenu = () => {
    const kinds: Array<DeviceKind | 'all'> = ['all', ...KIND_ORDER.filter(kind => kind !== 'self')];
    const label = (kind: DeviceKind | 'all') => kind === 'all' ? t('devicesPage.filter.all') : kindShortLabel(kind);
    const dropdown = createDropdown({
      label: t('devicesPage.filter.label', { kind: label(filter) }), variant: 'secondary', size: 'sm', align: 'end',
      items: kinds.map(kind => ({ id: kind, label: label(kind) })),
      onSelect: id => { filter = id as DeviceKind | 'all'; render(store.snapshot()); focus('filter'); },
    });
    const trigger = dropdown.el.querySelector('button')!;
    trigger.dataset.focusKey = 'filter';
    trigger.append(glyph('m6 9 6 6 6-6'));
    dropdown.el.dataset.filter = '';
    closeFilter = dropdown.close;
    return dropdown.el;
  };

  const fleetRow = (row: DeviceRow, stale: boolean) => {
    const item = el('li', `devices-row devices-row--${row.state}`);
    item.dataset.deviceKey = row.key;
    const name = el('div', 'devices-row__identity');
    const text = el('div', 'devices-row__text');
    const title = el('div', 'devices-row__title ui-row ui-row--wrap');
    const display = deviceDisplayName(row);
    const strong = el('strong', '', display);
    if (display !== row.name) strong.title = row.name;
    title.append(strong);
    if (row.isDefault) title.append(el('span', 'ui-badge devices-chip', t('devicesPage.defaultBadge')));
    const role = row.kind === 'self' ? '' : roleLabel(row.kind);
    const sub = [display !== role ? role : '', row.system !== row.name ? row.system : ''].filter(Boolean);
    text.append(title);
    if (sub.length) text.append(el('div', 'devices-muted', sub.join(' · ')));
    if (row.outdated) text.append(el('div', 'devices-muted devices-warn', t('devicesPage.updateAvailable')));
    name.append(deviceIcon(row.kind), text);
    const status = el('div', 'devices-row__status');
    status.append(statusCell(row, now(), stale));
    const allowed = el('div', 'devices-row__caps');
    allowed.setAttribute('role', 'group');
    allowed.setAttribute('aria-label', t('devicesPage.col.allowed'));
    allowed.append(capabilityLine(row));
    const actions = el('div', 'devices-row__actions ui-row ui-row--wrap');
    if (row.state === 'pending' && row.nodeId) {
      const nodeId = row.nodeId;
      const focusKey = `review:${row.key}`;
      const review = createButton({ label: t('devicesPage.action.review'), variant: 'primary', size: 'sm',
        onClick: () => ports.openWizard(nodeId, focusKey) });
      review.dataset.focusKey = focusKey;
      actions.append(review);
    }
    if (row.route === 'browser_relay' && row.state !== 'online' && relay === 'idle') {
      const start = createButton({ label: t('devicesPage.relay.start'), variant: 'secondary', size: 'sm',
        onClick: () => ports.ensureRelay() });
      start.dataset.focusKey = `relay:${row.key}`;
      actions.append(start);
    }
    item.append(name, status, allowed, detailsButton(row));
    if (actions.childElementCount) item.append(actions);
    return item;
  };

  const detailsButton = (row: DeviceRow) => {
    const open = createButton({ label: t('devicesPage.action.details'), variant: 'ghost', size: 'sm',
      onClick: () => ports.openDevice(row.key) });
    open.classList.add('devices-details-button');
    open.append(glyph('m9 6 6 6-6 6'));
    open.setAttribute('aria-label', t('devicesPage.action.detailsFor', { name: row.name }));
    open.dataset.focusKey = `open:${row.key}`;
    return open;
  };

  const topology = (snapshot: DevicesSnapshot, open: boolean) => {
    const details = el('details', 'devices-topology');
    const summary = createDisclosureSummary(document, t('devicesPage.topology.title'));
    summary.classList.add('devices-topology__summary');
    summary.dataset.focusKey = 'topology';
    const content = el('div');
    const sync = () => {
      if (details.open && snapshot.fleet) {
        const host = snapshot.sources?.home.state === 'ok' ? snapshot.sources.home.value.host : window.location.host;
        if (!content.firstChild) content.append(renderTopology(snapshot.fleet, host, snapshot.disconnected));
      } else content.replaceChildren();
    };
    details.append(summary, content);
    details.open = open;
    sync();
    details.addEventListener('toggle', sync);
    return details;
  };

  const unsubscribe = store.subscribe(render);
  const unsubscribeRelay = subscribeRelay(state => { relay = state; render(store.snapshot()); });
  const onLanguage = () => render(store.snapshot());
  window.addEventListener('tofu:language-change', onLanguage);
  return {
    root: page,
    focus,
    dispose() {
      disposed = true;
      hubController?.dispose();
      hubController = null;
      closePreflight?.();
      closeObservations?.();
      closeFilter?.();
      unsubscribe();
      unsubscribeRelay();
      window.removeEventListener('tofu:language-change', onLanguage);
      page.remove();
      hubHost.remove();
      hubWorkbench.remove();
    },
  };
}

