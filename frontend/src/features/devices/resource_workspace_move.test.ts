// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/transport';
import { t } from '../../i18n';
import type { FabricNodeSummary, FabricWorkspaceSummary, ResourceWorkspaceMoveAdvice } from './model';
import { openWorkspaceMoveCheck } from './resource_workspace_move';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
});
afterEach(() => { document.body.replaceChildren(); });

const address = 'tofu://workspace/reports/files/';
const archive = 'tofu://workspace/reports/archive/';
const workspace: FabricWorkspaceSummary = {
  id: 'reports', name: 'Reports', bindings: [
    { alias: 'files', node_id: 'old', resource_id: 'original', mode: 'read_write', uri: address, primary: true },
    { alias: 'archive', node_id: 'old', resource_id: 'history', mode: 'read_write', uri: archive },
  ],
};
const nodes: FabricNodeSummary[] = ['old', 'new', 'other'].map(id => ({
  id, name: id, online: true, roles: [], labels: [], access: ['native'], resources: [],
}));
function available(uri = address, destination = 'new'): ResourceWorkspaceMoveAdvice {
  return {
    evidence: 'proposed_workspace_move',
    workspace_move: {
      address: uri, workspace_name: workspace.name,
      source: { node: 'old', name: 'Current node', path: '/workspace' },
      destination: { node: destination, name: 'Destination node', path: '/destination' },
      execution: { state: 'authorized' }, runtimes: { state: 'available', required: ['git'] },
      network: { state: 'authorized' },
      review_request: { operation: 'move_workspace', selection: {
        workspace: uri, destination_node: destination, destination_directory: 'new-root', placement_digest: 'a'.repeat(64),
      } },
    },
  };
}
const button = (label: string) => [...document.querySelectorAll('button')].find(item => item.textContent === label);

it('finds a destination using only the binding and hands the pinned result to the existing review', async () => {
  const load = vi.fn().mockResolvedValue(available());
  const closed = vi.fn();
  const review = vi.fn();
  openWorkspaceMoveCheck(load, workspace, undefined, nodes, closed, review);
  expect(load.mock.calls[0][0]).toEqual({ workspace: address });
  const label = t('devicesPage.change.moveWorkspace');
  await vi.waitFor(() => expect(button(label)).toBeDefined());
  expect(document.body.textContent).toContain('/destination');
  expect(review).not.toHaveBeenCalled();
  button(label)!.click();
  await vi.waitFor(() => expect(review).toHaveBeenCalledExactlyOnceWith(available().workspace_move.review_request));
  expect(closed).toHaveBeenCalledOnce();
  expect(load.mock.calls[0][1].aborted).toBe(true);
});

it('clears an older result when the binding or target changes', async () => {
  let resolveOld!: (plan: ResourceWorkspaceMoveAdvice) => void;
  const old = new Promise<ResourceWorkspaceMoveAdvice>(resolve => { resolveOld = resolve; });
  const load = vi.fn().mockReturnValueOnce(old)
    .mockResolvedValueOnce(available(archive))
    .mockResolvedValueOnce(available(archive, 'other'));
  const review = vi.fn();
  const close = openWorkspaceMoveCheck(load, workspace, undefined, nodes, vi.fn(), review);
  const [binding, destination] = document.querySelectorAll('select');
  binding.value = archive;
  binding.dispatchEvent(new Event('change'));
  expect(load.mock.calls[0][1].aborted).toBe(true);
  expect(load.mock.calls[1][0]).toEqual({ workspace: archive });
  destination.value = 'other';
  destination.dispatchEvent(new Event('change'));
  expect(load.mock.calls[1][1].aborted).toBe(true);
  expect(load.mock.calls[2][0]).toEqual({ workspace: archive, destination_node: 'other' });
  resolveOld(available());
  const label = t('devicesPage.change.moveWorkspace');
  await vi.waitFor(() => expect(button(label)).toBeDefined());
  button(label)!.click();
  await vi.waitFor(() => expect(review).toHaveBeenCalledExactlyOnceWith(available(archive, 'other').workspace_move.review_request));
  close();
});

it('shows the missing shared access and can group the checked destination’s approvals', async () => {
  const pending = available();
  const serviceReview = (name: string) => {
    const target = 'tofu://service/' + name;
    return {
      state: 'approval_required', consumer: 'new', target, reason: 'share_missing',
      review_request: { operation: 'share_named_service', service_id: target, paired_nodes: true },
    };
  };
  const services = [serviceReview('reports-db'), serviceReview('files')];
  pending.workspace_move.network = { state: 'approval_required', service_reviews: services };
  const review = vi.fn();
  openWorkspaceMoveCheck(vi.fn().mockResolvedValue(pending), workspace, address, nodes, vi.fn(), review);
  const label = t('devicesPage.change.review');
  await vi.waitFor(() => expect(button(label)).toBeDefined());
  expect(document.body.textContent).toContain('tofu://service/reports-db');
  expect(button(t('devicesPage.change.moveWorkspace'))).toBeUndefined();
  button(label)!.click();
  await vi.waitFor(() => expect(review).toHaveBeenCalledExactlyOnceWith(
    { operation: 'approve_command_access', changes: services.map(item => item.review_request) },
    { scope: { workspace: address, destination_node: 'new' },
      source: pending.workspace_move.source, destination: pending.workspace_move.destination },
  ));
});

it('includes execution approval only after an explicit request', async () => {
  const draft = available();
  draft.workspace_move.execution = { state: 'approval_required' };
  const pinned = draft.workspace_move.review_request as { selection: Record<string, unknown> };
  pinned.selection.workspace_exec = true;
  const load = vi.fn()
    .mockRejectedValueOnce(new ApiError('A command grant is required', { code: 'no_eligible_resource' }))
    .mockResolvedValueOnce(draft);
  const review = vi.fn();
  const close = openWorkspaceMoveCheck(load, workspace, address, nodes, vi.fn(), review);
  const label = t('devicesPage.resources.moveIncludeExecution');
  await vi.waitFor(() => expect(button(label)).toBeDefined());
  expect(load.mock.calls[0][0]).toEqual({ workspace: address });
  expect(review).not.toHaveBeenCalled();
  button(label)!.click();
  expect(load.mock.calls[1][0]).toEqual({ workspace: address, workspace_exec: true });
  await vi.waitFor(() => expect(button(t('devicesPage.change.moveWorkspace'))).toBeDefined());
  close();
});

it('shows a missing toolchain before offering any network approval', async () => {
  const blocked = available();
  blocked.workspace_move.runtimes = { state: 'unavailable', required: ['git'], message: 'Git unavailable' };
  blocked.workspace_move.network = { state: 'approval_required', service_reviews: [{
    state: 'approval_required', consumer: 'new', target: 'tofu://service/db', reason: 'share_missing',
    review_request: { operation: 'share_named_service', service_id: 'tofu://service/db', paired_nodes: true },
  }] };
  const close = openWorkspaceMoveCheck(vi.fn().mockResolvedValue(blocked), workspace, address, nodes, vi.fn(), vi.fn());
  await vi.waitFor(() => expect(document.body.textContent).toContain('Git unavailable'));
  expect(document.body.textContent).toContain(t('devicesPage.resources.moveUnavailable'));
  expect(button(t('devicesPage.change.review'))).toBeUndefined();
  expect(button(t('devicesPage.change.moveWorkspace'))).toBeUndefined();
  close();
});

it('keeps a changed directory out of the move review until the owner checks again', async () => {
  const original = available(archive).workspace_move;
  const next = available(archive);
  next.workspace_move.destination.path = '/new-placement';
  const scope = { workspace: archive, destination_node: 'new' };
  const load = vi.fn().mockResolvedValue(next);
  const review = vi.fn();
  const close = openWorkspaceMoveCheck(load, workspace, address, nodes, vi.fn(), review, {
    scope, source: original.source, destination: original.destination,
  });
  await vi.waitFor(() => expect(document.body.textContent).toContain(t('devicesPage.resources.movePlacementChanged')));
  expect(document.body.textContent).toContain('/new-placement');
  expect(button(t('devicesPage.change.moveWorkspace'))).toBeUndefined();
  expect(review).not.toHaveBeenCalled();
  button(t('devicesPage.retry'))!.click();
  await vi.waitFor(() => expect(button(t('devicesPage.change.moveWorkspace'))).toBeDefined());
  expect(load.mock.calls.map(([request]) => request)).toEqual([scope, scope]);
  close();
});
