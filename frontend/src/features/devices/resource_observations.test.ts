// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import { openResourceObservations } from './resource_observations';
import type { ResourceObservations } from './model';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});
afterEach(() => document.body.replaceChildren());

it('shows scope, last report, and live connection state independently', async () => {
  const workspace = 'tofu://workspace/project/branch';
  const result: ResourceObservations = {
    evidence: 'resource_observations', workspace,
    nodes: [{
      node_id: 'gpu-01', name: 'GPU Server', online: false,
      report: { source: 'native', observed_at: 1_700_000_000, stale: true },
      compute: { accelerators: [{ kind: 'gpu', model: 'RTX 3090', count: 7, memory_gib_per_device: 24 }] },
      storage: { scope: 'node_report', disk_free_gib: 0, disk_total_gib: 2 },
      runtimes: { cargo: { available: true, version: '1.99' }, go: { available: false } },
      network: { states: { stale: 2 } },
    }],
  };
  const load = vi.fn().mockResolvedValue(result);
  const close = openResourceObservations(load, { workspace }, vi.fn());
  await Promise.resolve();
  const dialog = document.querySelector('dialog')!;
  expect(load).toHaveBeenCalledWith({ workspace }, expect.any(AbortSignal));
  expect(dialog.querySelector('code')?.textContent).toBe(workspace);
  expect(dialog.querySelector('time')?.dateTime).toBe('2023-11-14T22:13:20.000Z');
  expect(dialog.textContent).toContain(t('devicesPage.state.offline'));
  expect(dialog.textContent).toContain(t('devicesPage.fabric.reach.stale'));
  expect(dialog.textContent).toContain('7 × RTX 3090 · 24 GiB');
  expect(dialog.textContent).toContain(t('devicesPage.observations.nodeStorage'));
  expect(dialog.textContent).toContain(t('devicesPage.observations.freeStorage', { size: '0 GiB' }));
  expect(dialog.textContent).toContain('cargo 1.99');
  close();
});

it('cancels the scoped request when the dialog closes and ignores its late result', async () => {
  const closed = vi.fn();
  let finish!: (value: ResourceObservations) => void;
  const load = vi.fn().mockImplementation(() => new Promise<ResourceObservations>(resolve => { finish = resolve; }));
  const close = openResourceObservations(load, { node: 'home' }, closed);
  const dialog = document.querySelector('dialog')!;
  const signal = load.mock.calls[0]![1] as AbortSignal;
  expect(signal.aborted).toBe(false);
  close();
  finish({ evidence: 'resource_observations', nodes: [{ node_id: 'home', name: 'Late node', online: true }] });
  await Promise.resolve();
  expect(signal.aborted).toBe(true);
  expect(dialog.isConnected).toBe(false);
  expect(dialog.textContent).not.toContain('Late node');
  expect(closed).toHaveBeenCalledOnce();
});
