/** Interactive project topology, over the existing bounded graph projection.
 * Owns only selection, history disclosure, keyed DOM patching, and zoom.
 * No fetches, timers, observers or execution state; the embedding surface
 * retains preferences across pushes and patches `[data-node-id]` cards in place.
 */
import { createButton } from '../ui';
import { t } from '../i18n';

import { createCoordinationReference } from './project-coordination-reference';
import { layoutCoordinationGraph, COORDINATION_GRAPH_GEOMETRY,
  type CoordinationGraph, type CoordinationGraphNode } from './project-coordination-graph';

export interface CoordinationCanvasState {
  selectedId?: string;
  showHistory?: boolean;
  zoom?: number;
  graphOpen?: boolean;
  workPage?: number;
  workFilter?: 'all' | 'active' | 'attention' | 'completed';
}

export type CoordinationCanvasElement = HTMLElement & {
  update(nextGraph: CoordinationGraph): void;
};

const archived = (node: CoordinationGraphNode) => node.status === 'completed' || node.status === 'cancelled';
const text = (value: string, tag = 'span', className = '') => {
  const el = document.createElement(tag);
  el.textContent = value;
  el.className = className;
  return el;
};
const titleOf = (node: CoordinationGraphNode) => (
  node.kind === 'coordinator' ? t('projectCoordination.coordinator') : node.title
);
const statusOf = (node: CoordinationGraphNode) => (
  node.kind === 'coordinator'
    ? t('projectCoordination.graph.coordinatorRole')
    : node.kind === 'reference'
      ? t('projectCoordination.graph.reference')
      : t(`projectCoordination.graph.status.${node.status || 'unknown'}`)
);

function signalGlyphOf(node: CoordinationGraphNode): string {
  if (node.kind === 'coordinator') return '◎';
  if (node.kind === 'reference') return '?';
  switch (node.status) {
    case 'completed': return '✓';
    case 'failed': return '!';
    case 'cancelled': return '−';
    case 'blocked': return 'Ⅱ';
    case 'running': return '◉';
    case 'queued': return '◌';
    default: return '◇';
  }
}

function formatNodeElapsed(node: CoordinationGraphNode): string {
  let ms = typeof node.elapsedMs === 'number' && Number.isFinite(node.elapsedMs)
    ? node.elapsedMs
    : null;
  if (ms === null && typeof node.startedAt === 'number' && Number.isFinite(node.startedAt)) {
    const startMs = node.startedAt > 1e12 ? node.startedAt : node.startedAt * 1000;
    const diff = Date.now() - startMs;
    if (diff >= 0) ms = diff;
  }
  if (ms === null || ms < 0) return '';
  const totalSec = Math.floor(ms / 1000);
  if (totalSec < 60) return `${totalSec}s`;
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  if (mins < 60) return `${mins}m ${String(secs).padStart(2, '0')}s`;
  const hrs = Math.floor(mins / 60);
  const remMins = mins % 60;
  return `${hrs}h ${String(remMins).padStart(2, '0')}m`;
}

/** Keep ancestors of current work, even completed ones: hiding them would erase
 * the dependency that explains a blocked node. Never manufacture dispatch edges
 * for historical Board records whose source is not recorded. */
export function visibleCoordinationGraph(graph: CoordinationGraph, state: CoordinationCanvasState): CoordinationGraph {
  if (state.showHistory) return graph;
  const visible = new Set(graph.nodes.filter(node => node.kind === 'coordinator' || node.id === state.selectedId || !archived(node)).map(node => node.id));
  for (let pass = 0; pass < graph.nodes.length; pass++) {
    let changed = false;
    for (const edge of graph.edges) {
      if (visible.has(edge.to) && !visible.has(edge.from)) { visible.add(edge.from); changed = true; }
    }
    if (!changed) break;
  }
  return {
    ...graph,
    nodes: graph.nodes.filter(node => visible.has(node.id)),
    edges: graph.edges.filter(edge => visible.has(edge.from) && visible.has(edge.to)),
  };
}

interface NodeDomEntry {
  card: HTMLElement;
  signalEl: HTMLElement;
  selectButton: HTMLButtonElement;
  titleEl: HTMLElement;
  metaEl: HTMLElement;
  pillEl: HTMLElement;
  elapsedEl: HTMLElement;
  depsEl: HTMLElement;
  digestEl: HTMLElement;
}

export function createCoordinationCanvas(initialGraph: CoordinationGraph, navigate: (id: string) => void, ports: {
  state: CoordinationCanvasState; digest(node: CoordinationGraphNode): string;
}): CoordinationCanvasElement {
  const { state, digest } = ports;
  let currentGraph = initialGraph;
  const root = Object.assign(document.createElement('div'), {
    update: (_nextGraph: CoordinationGraph) => {},
  }) as CoordinationCanvasElement;
  root.className = 'coordination-canvas';

  const toolbar = document.createElement('div');
  toolbar.className = 'coordination-canvas-toolbar';
  toolbar.setAttribute('role', 'group');
  toolbar.setAttribute('aria-label', t('projectCoordination.graph.controls'));

  const history = createButton({
    label: '',
    size: 'sm',
    variant: 'ghost',
    onClick: () => {
      state.showHistory = !state.showHistory;
      if (!state.showHistory && currentGraph.nodes.some(node => node.id === state.selectedId && archived(node))) {
        state.selectedId = undefined;
      }
      render();
    },
  });
  history.dataset.coordinationFocus = 'graph-history';

  const zoomLabel = text('', 'span', 'coordination-zoom-label');
  const setZoom = (value: number) => {
    state.zoom = Math.max(0.5, Math.min(1.5, value));
    root.style.setProperty('--coordination-zoom', String(state.zoom));
    zoomLabel.textContent = `${Math.round(state.zoom * 100)}%`;
    zoomOut.disabled = state.zoom <= 0.5;
    zoomIn.disabled = state.zoom >= 1.5;
  };
  const zoomOut = createButton({ label: '−', size: 'sm', variant: 'ghost', onClick: () => setZoom((state.zoom ?? 1) - 0.25) });
  zoomOut.setAttribute('aria-label', t('projectCoordination.graph.zoomOut'));
  zoomOut.dataset.coordinationFocus = 'graph-zoom-out';
  const zoomIn = createButton({ label: '+', size: 'sm', variant: 'ghost', onClick: () => setZoom((state.zoom ?? 1) + 0.25) });
  zoomIn.setAttribute('aria-label', t('projectCoordination.graph.zoomIn'));
  zoomIn.dataset.coordinationFocus = 'graph-zoom-in';
  const reset = createButton({
    label: t('projectCoordination.graph.resetView'),
    size: 'sm',
    variant: 'ghost',
    onClick: () => {
      setZoom(1);
      viewport.scrollTo?.({ left: 0, top: 0 });
    },
  });
  reset.dataset.coordinationFocus = 'graph-reset';
  toolbar.append(history, zoomOut, zoomLabel, zoomIn, reset);

  const viewport = document.createElement('div');
  viewport.className = 'coordination-graph-viewport';
  viewport.tabIndex = 0;
  viewport.setAttribute('role', 'region');
  viewport.setAttribute('aria-label', t('projectCoordination.graph.viewport'));
  viewport.dataset.coordinationFocus = 'graph-viewport';
  viewport.dataset.coordinationScroll = 'graph-viewport';

  // Persistent DOM layers so live status updates reconcile nodes & edges by key
  // without discarding unchanged DOM subtrees or clobbering keyboard focus.
  const sheet = document.createElement('div');
  sheet.className = 'coordination-graph-sheet';
  const stage = document.createElement('div');
  stage.className = 'coordination-graph-stage';
  sheet.append(stage);
  viewport.append(sheet);

  const emptyMessage = text('', 'p', 'coordination-canvas-empty');
  emptyMessage.hidden = true;
  viewport.append(emptyMessage);

  const svgLayers = new Map<number, { svg: SVGSVGElement; paths: Map<string, SVGPathElement> }>();
  for (const columns of [1, 2, 3]) {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.classList.add('coordination-graph-edges');
    svg.dataset.columns = String(columns);
    svg.setAttribute('aria-hidden', 'true');
    stage.append(svg);
    svgLayers.set(columns, { svg, paths: new Map() });
  }

  const nodeEntries = new Map<string, NodeDomEntry>();

  const inspector = document.createElement('section');
  inspector.className = 'coordination-node-inspector';
  inspector.hidden = true;
  inspector.setAttribute('aria-label', t('projectCoordination.graph.details'));
  inspector.setAttribute('aria-live', 'polite');

  const legend = document.createElement('div');
  legend.className = 'coordination-edge-legend';

  root.append(toolbar, viewport, inspector, legend);
  setZoom(state.zoom ?? 1);

  function syncEdgeLegend(): void {
    legend.replaceChildren();
    for (const kind of ['dispatch', 'dependency', 'rework'] as const) {
      if (!currentGraph.edges.some(edge => edge.kind === kind)) continue;
      const label = text(t(`projectCoordination.graph.edge.${kind}`));
      label.dataset.edgeLegend = kind;
      legend.append(label);
    }
  }

  function select(id: string, toggle = false): void {
    state.selectedId = toggle && state.selectedId === id ? undefined : id;
    const selectedId = state.selectedId;

    // Highlight connected edges & neighboring nodes cleanly when a node is selected.
    const connectedNodes = new Set<string>();
    if (selectedId) connectedNodes.add(selectedId);
    for (const { paths } of svgLayers.values()) {
      for (const path of paths.values()) {
        const from = path.getAttribute('data-edge-from') || '';
        const to = path.getAttribute('data-edge-to') || '';
        const touches = Boolean(selectedId && (from === selectedId || to === selectedId));
        if (touches) {
          connectedNodes.add(from);
          connectedNodes.add(to);
          path.setAttribute('data-edge-active', 'true');
          path.removeAttribute('data-edge-dim');
        } else if (selectedId) {
          path.removeAttribute('data-edge-active');
          path.setAttribute('data-edge-dim', 'true');
        } else {
          path.removeAttribute('data-edge-active');
          path.removeAttribute('data-edge-dim');
        }
      }
    }

    for (const [nodeId, entry] of nodeEntries.entries()) {
      const selected = nodeId === selectedId;
      entry.card.dataset.selected = String(selected);
      if (selectedId && connectedNodes.has(nodeId) && !selected) {
        entry.card.dataset.connected = 'true';
      } else {
        delete entry.card.dataset.connected;
      }
      entry.selectButton.setAttribute('aria-pressed', String(selected));
    }

    inspector.replaceChildren();
    const node = currentGraph.nodes.find(item => item.id === selectedId);
    inspector.hidden = !node;
    if (!node) return;
    const headingRow = document.createElement('div');
    headingRow.className = 'coordination-inspector-header';
    headingRow.append(text(titleOf(node), 'strong'));
    const pill = text(statusOf(node), 'span', 'coordination-node-state-pill');
    if (node.status) pill.dataset.status = node.status;
    headingRow.append(pill);
    const elapsed = formatNodeElapsed(node);
    if (elapsed) headingRow.append(text(elapsed, 'span', 'coordination-node-elapsed'));
    inspector.append(headingRow);
    if (node.summary) inspector.append(text(digest(node) || node.summary, 'p'));
    if (node.revoked) inspector.append(text(t('projectCoordination.graph.revoked'), 'small'));
    if (node.delivered !== undefined) {
      inspector.append(text(t(node.delivered
        ? 'projectCoordination.graph.deliveryConfirmed'
        : 'projectCoordination.graph.deliveryUnconfirmed'), 'small'));
    }
    if (node.dependencyUnknown) inspector.append(text(t('projectCoordination.graph.dependencyUnknown'), 'small'));
    for (const edge of currentGraph.edges.filter(edge => edge.to === node.id && edge.kind !== 'dispatch')) {
      const source = currentGraph.nodes.find(item => item.id === edge.from);
      const label = t(
        edge.kind === 'rework' ? 'projectCoordination.graph.reworkOf' : 'projectCoordination.graph.dependsOn',
        { task: source ? titleOf(source) : edge.reference?.assignmentId || '' },
      );
      inspector.append(text(label + (edge.status ? ` · ${t(`projectCoordination.graph.dependency.${edge.status}`)}` : ''), 'small'));
    }
    inspector.append(createCoordinationReference(node.reference || { conversationId: node.conversationId }, `graph:${node.id}`));
    if (node.conversationId) {
      const open = createButton({
        label: t('projectCoordination.graph.openConversation', { task: titleOf(node) }),
        size: 'sm',
        wrap: true,
        onClick: () => navigate(node.conversationId!),
      });
      open.dataset.coordinationFocus = `graph-open:${node.id}`;
      inspector.append(open);
    } else if (node.kind === 'task') {
      inspector.append(text(t('projectCoordination.graph.missingConversation'), 'small'));
    }
  }

  function ensureNodeEntry(node: CoordinationGraphNode): NodeDomEntry {
    const existing = nodeEntries.get(node.id);
    if (existing) return existing;

    const card = document.createElement('article');
    card.className = 'coordination-graph-node';
    card.dataset.nodeId = node.id;

    const signalEl = text('', 'span', 'coordination-node-signal');
    signalEl.setAttribute('aria-hidden', 'true');

    const titleEl = text('', 'span', 'coordination-node-title');
    const selectButton = createButton({
      label: '',
      size: 'sm',
      variant: 'ghost',
      wrap: true,
      onClick: () => select(node.id, true),
    });
    selectButton.replaceChildren(titleEl);
    selectButton.dataset.coordinationFocus = `graph-node:${node.id}`;

    const metaEl = document.createElement('div');
    metaEl.className = 'coordination-node-meta';
    const pillEl = text('', 'span', 'coordination-node-state-pill');
    const elapsedEl = text('', 'span', 'coordination-node-elapsed');
    const depsEl = text('', 'span', 'coordination-node-deps');
    metaEl.append(pillEl, elapsedEl, depsEl);

    const digestEl = text('', 'span', 'coordination-node-digest');
    card.append(signalEl, selectButton, metaEl, digestEl);
    stage.append(card);

    const entry: NodeDomEntry = {
      card,
      signalEl,
      selectButton,
      titleEl,
      metaEl,
      pillEl,
      elapsedEl,
      depsEl,
      digestEl,
    };
    nodeEntries.set(node.id, entry);
    return entry;
  }

  function render(): void {
    const historyCount = currentGraph.nodes.filter(archived).length;
    history.textContent = t(
      state.showHistory ? 'projectCoordination.graph.hideHistory' : 'projectCoordination.graph.showHistory',
      { count: historyCount },
    );
    history.setAttribute('aria-pressed', String(!!state.showHistory));
    history.hidden = historyCount === 0;
    syncEdgeLegend();

    const visible = visibleCoordinationGraph(currentGraph, state);
    if (!visible.nodes.some(node => node.id === state.selectedId)) state.selectedId = undefined;

    const { width, height } = COORDINATION_GRAPH_GEOMETRY;
    const visibleNodeIds = new Set<string>();

    // Count non-dispatch dependency/rework edges per node for at-a-glance topology badges.
    const depCountByNode = new Map<string, number>();
    for (const edge of visible.edges) {
      if (edge.kind === 'dispatch') continue;
      depCountByNode.set(edge.to, (depCountByNode.get(edge.to) ?? 0) + 1);
    }

    // Keyed patch of [data-node-id] cards in place.
    for (const node of visible.nodes) {
      visibleNodeIds.add(node.id);
      const entry = ensureNodeEntry(node);
      if (entry.card.dataset.nodeKind !== node.kind) entry.card.dataset.nodeKind = node.kind;
      if (node.status) {
        if (entry.card.dataset.status !== node.status) entry.card.dataset.status = node.status;
      } else {
        delete entry.card.dataset.status;
      }

      const nextTitle = titleOf(node);
      const nextStatus = statusOf(node);
      const nextAria = `${nextTitle} · ${nextStatus}`;
      if (entry.titleEl.textContent !== nextTitle) entry.titleEl.textContent = nextTitle;
      if (entry.selectButton.getAttribute('aria-label') !== nextAria) {
        entry.selectButton.setAttribute('aria-label', nextAria);
      }

      const nextSignal = signalGlyphOf(node);
      if (entry.signalEl.textContent !== nextSignal) entry.signalEl.textContent = nextSignal;
      if (entry.signalEl.title !== nextStatus) entry.signalEl.title = nextStatus;

      if (entry.pillEl.textContent !== nextStatus) entry.pillEl.textContent = nextStatus;
      if (node.status) entry.pillEl.dataset.status = node.status;
      else delete entry.pillEl.dataset.status;

      const nextElapsed = formatNodeElapsed(node);
      entry.elapsedEl.hidden = !nextElapsed;
      if (entry.elapsedEl.textContent !== nextElapsed) entry.elapsedEl.textContent = nextElapsed;

      const depCount = depCountByNode.get(node.id) ?? 0;
      const nextDeps = depCount > 0 ? `↳ ${depCount}` : '';
      entry.depsEl.hidden = depCount === 0;
      if (entry.depsEl.textContent !== nextDeps) entry.depsEl.textContent = nextDeps;

      const summary = node.kind === 'coordinator' ? '' : digest(node);
      entry.digestEl.hidden = !summary;
      if (entry.digestEl.textContent !== summary) entry.digestEl.textContent = summary;
    }

    // Remove nodes no longer visible.
    for (const [nodeId, entry] of nodeEntries.entries()) {
      if (visibleNodeIds.has(nodeId)) continue;
      entry.card.remove();
      nodeEntries.delete(nodeId);
    }

    // Keyed patch of SVG edges and responsive coordinates across 1/2/3 column layouts.
    for (const columns of [1, 2, 3]) {
      const layout = layoutCoordinationGraph(visible, columns);
      sheet.style.setProperty(`--graph-width-${columns}`, String(layout.width));
      sheet.style.setProperty(`--graph-height-${columns}`, String(layout.height));

      const layer = svgLayers.get(columns)!;
      const nextViewBox = `0 0 ${layout.width} ${layout.height}`;
      if (layer.svg.getAttribute('viewBox') !== nextViewBox) {
        layer.svg.setAttribute('viewBox', nextViewBox);
      }

      const seenEdgeKeys = new Set<string>();
      for (const edge of visible.edges) {
        const a = layout.positions.get(edge.from);
        const b = layout.positions.get(edge.to);
        if (!a || !b) continue;
        const edgeKey = `${edge.from}->${edge.to}:${edge.kind}`;
        seenEdgeKeys.add(edgeKey);
        const x1 = a.x + width / 2;
        const y1 = a.y + height;
        const x2 = b.x + width / 2;
        const y2 = b.y;
        const bend = y2 > y1 ? (y1 + y2) / 2 : y1 + 1;
        const d = `M ${x1} ${y1} C ${x1} ${bend}, ${x2} ${bend}, ${x2} ${y2}`;

        let path = layer.paths.get(edgeKey);
        if (!path) {
          path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
          path.setAttribute('data-edge-key', edgeKey);
          path.setAttribute('data-edge-kind', edge.kind);
          path.setAttribute('data-edge-from', edge.from);
          path.setAttribute('data-edge-to', edge.to);
          layer.svg.append(path);
          layer.paths.set(edgeKey, path);
        }
        if (path.getAttribute('d') !== d) path.setAttribute('d', d);
        if (edge.status) path.setAttribute('data-edge-status', edge.status);
        else path.removeAttribute('data-edge-status');
      }

      for (const [edgeKey, path] of layer.paths.entries()) {
        if (seenEdgeKeys.has(edgeKey)) continue;
        path.remove();
        layer.paths.delete(edgeKey);
      }

      for (const [id, position] of layout.positions) {
        const entry = nodeEntries.get(id);
        if (!entry) continue;
        entry.card.style.setProperty(`--graph-x-${columns}`, String(position.x));
        entry.card.style.setProperty(`--graph-y-${columns}`, String(position.y));
      }
    }

    const hasTasks = visible.nodes.some(node => node.kind === 'task');
    emptyMessage.hidden = hasTasks;
    if (!hasTasks) {
      emptyMessage.textContent = t(
        currentGraph.total ? 'projectCoordination.graph.noActiveWork' : 'projectCoordination.graph.empty',
      );
    }
    select(state.selectedId || '');
  }

  root.update = (nextGraph: CoordinationGraph) => {
    currentGraph = nextGraph;
    render();
  };

  render();
  return root;
}
