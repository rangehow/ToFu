// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import { openResourceRouteCheck } from './resource_network_route';
import type { ResourceNetworkRouteAdvice } from './model';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});

afterEach(() => { document.body.replaceChildren(); });

const resource = { id: 'reports', name: 'Reports', address: 'tofu://service/reports' };
const uri = 'tofu://workspace/work/files/';
const center = {
  nodes: [],
  workspaces: [{
    id: 'work', name: 'Work', bindings: [{ alias: 'files', node_id: 'node-a', resource_id: 'files', uri, mode: 'read_write' as const }],
  }],
};
function available(provider: string): ResourceNetworkRouteAdvice {
  return { evidence: 'authorized_resource_placement', network: {
    mode: 'service_relay', provider, consumer: 'node-a', target: resource.address, protocol: 'http',
  } };
}

it('uses the exact workspace binding and ignores a result from the previous source', async () => {
  let old: (value: ResourceNetworkRouteAdvice) => void = () => {};
  const first = new Promise<ResourceNetworkRouteAdvice>(resolve => { old = resolve; });
  const load = vi.fn().mockReturnValueOnce(first).mockResolvedValueOnce(available('node-b'));
  const closed = vi.fn();
  const close = openResourceRouteCheck(load, center, resource, closed);
  expect(load.mock.calls[0][0]).toEqual({ network: resource.address });
  const select = document.querySelector('select')!;
  select.value = uri;
  select.dispatchEvent(new Event('change'));
  expect(load.mock.calls[0][1].aborted).toBe(true);
  expect(load.mock.calls[1][0]).toEqual({ network: resource.address, workspace: uri });
  old(available('stale-provider'));
  await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.resources.routeUsing', { node: 'node-b' })));
  expect(document.body.textContent).not.toContain('stale-provider');
  close();
  await vi.waitFor(() => expect(closed).toHaveBeenCalledOnce());
  expect(load.mock.calls[1][1].aborted).toBe(true);
});

it('opens the existing review only when the owner chooses it', async () => {
  const request = { operation: 'share_named_service', service_id: resource.address, offer_digest: 'b'.repeat(64) };
  const load = vi.fn().mockResolvedValue({ evidence: 'authorized_resource_placement', network: {
    state: 'approval_required', reason: 'share_missing', consumer: 'home', target: resource.address,
    review_request: request,
  } });
  const review = vi.fn();
  const closed = vi.fn();
  openResourceRouteCheck(load, center, resource, closed, review);
  await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.resources.routeApproval')));
  expect(review).not.toHaveBeenCalled();
  const button = Array.from(document.querySelectorAll('button')).find(item =>
    item.textContent === t('devicesPage.change.review'))!;
  button.click();
  await vi.waitFor(() => expect(review).toHaveBeenCalledExactlyOnceWith(request));
  expect(closed).toHaveBeenCalledOnce();
});

it('shows the placement failure and rechecks the same source on retry', async () => {
  const reason = 'The webpage is approved, but no provider is currently eligible.';
  const load = vi.fn().mockRejectedValueOnce(new Error(reason)).mockResolvedValueOnce(available('outlet'));
  const close = openResourceRouteCheck(load, center, resource, vi.fn());
  await vi.waitFor(() => expect(document.body.textContent).toContain(reason));
  expect(document.body.textContent).toContain(t('devicesPage.resources.routeUnavailable'));
  const retry = Array.from(document.querySelectorAll('button')).find(item =>
    item.textContent === t('devicesPage.retry'))!;
  retry.click();
  await vi.waitFor(() => expect(document.body.textContent)
    .toContain(t('devicesPage.resources.routeUsing', { node: 'outlet' })));
  expect(load.mock.calls[1][0]).toEqual(load.mock.calls[0][0]);
  close();
});
