/** On-demand view of the evidence behind a registered node or workspace binding. */
import { safeIsoString } from '../../core/format';
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner } from '../../ui';
import type { DevicesClient } from './client';
import { el, fullTime } from './dom';
import { reachabilityLabel } from './labels';
import type { FabricReachabilityState, ResourceObservation, ResourceObservationScope } from './model';

export type OpenResourceObservations = (scope: ResourceObservationScope, focusKey: string) => void;

function renderObservation(node: ResourceObservation): HTMLElement {
  const section = el('section', 'ui-stack');
  section.append(el('h3', 'devices-fabric__detail-title', node.name),
    el('span', node.online ? 'ui-badge ui-badge--success' : 'ui-badge',
      t(node.online ? 'devicesPage.state.online' : 'devicesPage.state.offline')));
  if (node.report) {
    const observed = el('time', 'devices-muted', t('devicesPage.observations.observedAt', {
      time: fullTime(node.report.observed_at * 1000),
    }));
    observed.dateTime = safeIsoString(node.report.observed_at * 1000);
    section.append(observed);
    if (node.report.stale) section.append(el('span', 'ui-badge', t('devicesPage.fabric.reach.stale')));
  } else {
    section.append(el('p', 'devices-muted', t('devicesPage.observations.noReport')));
  }

  const facts = el('dl', 'devices-fabric__kv-list');
  const number = new Intl.NumberFormat(document.documentElement.lang || undefined);
  const gib = (value: number) => number.format(value) + ' GiB';
  const fact = (label: string, value: string) => {
    const row = el('div', 'devices-fabric__kv');
    row.append(el('dt', 'devices-muted', label), el('dd', '', value));
    facts.append(row);
  };
  const { compute, storage, runtimes, network } = node;
  if (compute?.cpu_cores !== undefined) fact(t('devicesPage.fabric.cpu'), number.format(compute.cpu_cores));
  if (compute?.memory_gib !== undefined) fact(t('devicesPage.fabric.ram'), gib(compute.memory_gib));
  const accelerators = compute?.accelerators ?? [];
  if (accelerators.length) fact(t('devicesPage.fabric.gpu'), accelerators.map(accelerator => {
    const memory = accelerator.memory_gib_per_device;
    return [number.format(accelerator.count) + ' × ' + (accelerator.model || accelerator.kind),
      ...(memory !== undefined ? [gib(memory)] : [])].join(' · ');
  }).join(', '));
  if (storage) {
    const values = [];
    if (storage.disk_free_gib !== undefined) {
      values.push(t('devicesPage.observations.freeStorage', { size: gib(storage.disk_free_gib) }));
    }
    if (storage.disk_total_gib !== undefined) {
      values.push(t('devicesPage.observations.totalStorage', { size: gib(storage.disk_total_gib) }));
    }
    if (values.length) fact(t(storage.scope === 'home_data_volume'
      ? 'devicesPage.observations.homeStorage' : 'devicesPage.observations.nodeStorage'), values.join(' · '));
  }
  const available = Object.entries(runtimes ?? {}).filter(([, runtime]) => runtime.available);
  if (available.length) fact(t('devicesPage.fabric.runtimes'), available.map(([name, runtime]) =>
    [name, runtime.version].filter(Boolean).join(' ')).join(', '));
  const states = Object.entries(network?.states ?? {});
  if (states.length) fact(t('devicesPage.fabric.directReachability'), states.map(([state, count]) =>
    number.format(count) + ' × ' + reachabilityLabel(state as FabricReachabilityState)).join(' · '));
  if (facts.childElementCount) section.append(facts);
  return section;
}

export function openResourceObservations(
  load: NonNullable<DevicesClient['resourceObservations']>,
  scope: ResourceObservationScope,
  closed: () => void,
): () => void {
  const body = el('div', 'ui-stack resource-observations');
  const abort = new AbortController();
  const dialog = createDialog({
    title: t('devicesPage.observations.open'), body,
    actions: [{ id: 'close', label: t('common.close') }],
    onClose: () => abort.abort(),
  });

  const read = async () => {
    body.replaceChildren(createSpinner({ size: 'sm', label: t('devicesPage.observations.loading') }));
    try {
      const observations = await load(scope, abort.signal);
      if (abort.signal.aborted) return;
      if (observations.evidence !== 'resource_observations' || observations.nodes.length !== 1) {
        throw new Error(t('devicesPage.resources.unavailable'));
      }
      const content = document.createDocumentFragment();
      if (observations.workspace) content.append(el('code', 'resource-catalog__address', observations.workspace));
      content.append(renderObservation(observations.nodes[0]!));
      body.replaceChildren(content);
    } catch {
      if (abort.signal.aborted) return;
      body.replaceChildren(createAlert({ variant: 'error', title: t('devicesPage.resources.unavailable') }).el,
        createButton({ label: t('devicesPage.retry'), variant: 'secondary', onClick: () => void read() }));
    }
  };
  void dialog.open().then(closed);
  void read();
  return () => dialog.close();
}
