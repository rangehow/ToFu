/** On-demand workspace placement using the saved requirements and existing review. */
import { ApiError } from '../../api/transport';
import { parseNetworkResourceReview, parseWorkspaceMoveReviewRequest } from '../../conversation/presentation/resource-review';
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createField, createSpinner } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';
import type {
  FabricNodeSummary, FabricWorkspaceSummary, ResourceWorkspaceMoveAdvice, ResourceWorkspaceMoveScope, WorkspaceMoveRecheck,
} from './model';
import { renderResourceAccessReview } from './resource_access_review';
import type { ResourceCatalogReview } from './resource_catalog';

type WorkspaceMove = ResourceWorkspaceMoveAdvice['workspace_move'];
type MoveRoot = WorkspaceMove['source'];
type MoveResultScope = ResourceWorkspaceMoveScope & Partial<Pick<WorkspaceMoveRecheck['workspace_move'],
  'destination_directory' | 'placement_digest'>>;
export interface WorkspaceMoveContinuation {
  scope: ResourceWorkspaceMoveScope;
  source: MoveRoot;
  destination: MoveRoot;
}

function checkedWorkspaceMove(advice: ResourceWorkspaceMoveAdvice, scope: ResourceWorkspaceMoveScope): WorkspaceMove {
  const move = advice.workspace_move;
  if (advice.evidence !== 'proposed_workspace_move' || move?.address !== scope.workspace
      || move.source.node === move.destination.node
      || (scope.destination_node && move.destination.node !== scope.destination_node)) {
    throw new Error(t('devicesPage.resources.unavailable'));
  }
  return move;
}

function moveLocations(move: WorkspaceMove): HTMLElement {
  const locations = el('dl', 'resource-workspace-facts');
  for (const [label, root] of [
    ['devicesPage.change.workspaceSource', move.source], ['devicesPage.change.workspaceTarget', move.destination],
  ] as const) {
    const place = el('dd', 'ui-stack');
    place.append(el('strong', '', root.name), el('code', 'resource-catalog__address', root.path));
    locations.append(el('dt', '', t(label)), place);
  }
  return locations;
}

function renderMoveResult(
  result: HTMLElement, move: WorkspaceMove, scope: MoveResultScope,
  review?: (request: ResourceCatalogReview) => void, offerExecution?: () => void,
): void {
  const executionReady = move.execution.state === 'authorized'
    || (scope.workspace_exec && move.execution.state === 'approval_required');
  const runtimesReady = !move.runtimes || move.runtimes.state === 'available';
  const networkReady = !move.network || move.network.state === 'authorized';
  const ready = executionReady && runtimesReady && networkReady;
  const accessCanUnblock = executionReady && runtimesReady && move.network?.state === 'approval_required';
  const status = ready ? t('devicesPage.resources.moveReady') : accessCanUnblock
    ? t('devicesPage.resources.routeApproval') : t('devicesPage.resources.moveUnavailable');
  result.replaceChildren(createAlert({ variant: ready ? 'success' : 'warning', title: status }).el, moveLocations(move));
  for (const item of [move.runtimes, move.execution, move.network]) {
    const text = item?.message ?? item?.error?.message;
    if (text) result.append(el('p', '', text));
  }
  if (!executionReady && move.execution.state === 'approval_required' && runtimesReady) offerExecution?.();
  if (accessCanUnblock && review) {
    const reviews = (move.network?.service_reviews ?? []).flatMap(entry => {
      const route = entry as { consumer?: unknown; target?: unknown } | null;
      const access = route?.consumer === move.destination.node ? parseNetworkResourceReview(entry) : null;
      if (!access) return [];
      if (typeof route?.target === 'string') result.append(el('code', 'resource-catalog__address', route.target));
      return [access];
    });
    if (reviews.length) result.append(renderResourceAccessReview(reviews, review));
  }
  const request = parseWorkspaceMoveReviewRequest(move.review_request);
  if (ready && review && request?.selection.workspace === move.address
      && request.selection.destination_node === move.destination.node && request.selection.workspace_exec === scope.workspace_exec
      && (!scope.destination_directory || request.selection.destination_directory === scope.destination_directory)
      && (!scope.placement_digest || request.selection.placement_digest === scope.placement_digest)) {
    result.append(createButton({
      label: t('devicesPage.change.moveWorkspace'), variant: 'primary', onClick: () => review(request),
    }));
  }
}

function renderMoveError(result: HTMLElement, error: unknown, retry: () => void): void {
  result.replaceChildren(createAlert({
    variant: 'warning', title: t('devicesPage.resources.moveUnavailable'),
    ...(error instanceof Error && { body: error.message }),
  }).el, createButton({ label: t('devicesPage.retry'), variant: 'secondary', onClick: retry }));
}

export function openWorkspaceMoveCheck(
  load: NonNullable<DevicesClient['resourceWorkspaceMove']>,
  workspace: FabricWorkspaceSummary,
  preferredAddress: string | undefined,
  nodes: FabricNodeSummary[],
  closed: () => void,
  review?: (request: ResourceCatalogReview, continuation?: WorkspaceMoveContinuation) => void,
  continuation?: WorkspaceMoveContinuation,
): () => void {
  const bindings = workspace.bindings.filter(binding => binding.mode === 'read_write' && binding.uri);
  const selected = continuation
    ? bindings.find(binding => binding.uri === continuation.scope.workspace)
    : bindings.find(binding => binding.uri === preferredAddress) ?? bindings.find(binding => binding.primary) ?? bindings[0];
  if (!selected?.uri) return () => {};
  const binding = createField({
    label: t('devicesPage.change.workspaceBinding'), value: selected.uri,
    choices: bindings.map(item => ({ value: item.uri!, label: item.alias })),
  });
  const bindingControl = binding.control as HTMLSelectElement;
  const target = createField({ label: t('devicesPage.resources.moveDestination'), choices: [
    { value: '', label: t('devicesPage.resources.moveFindDestination') },
  ] });
  const destination = target.control as HTMLSelectElement;
  const address = el('code', 'resource-catalog__address');
  const result = el('div', 'ui-stack');
  result.setAttribute('aria-live', 'polite');
  const body = el('div', 'ui-stack');
  body.append(address);
  if (bindings.length > 1) body.append(binding.el);
  if (nodes.length > 1 || continuation) body.append(target.el);
  body.append(result);
  let read: AbortController | undefined;
  let afterClose: (() => void) | undefined;
  let expectedPlacement = continuation;
  const dialog = createDialog({
    title: t('devicesPage.resources.checkMove'), body,
    actions: [{ id: 'close', label: t('common.close') }],
    onClose: () => read?.abort(),
  });

  function resetDestination(): void {
    const binding = bindings.find(item => item.uri === bindingControl.value);
    const option = (value: string, label: string) => {
      const item = el('option', '', label);
      item.value = value;
      return item;
    };
    destination.replaceChildren(
      option('', t('devicesPage.resources.moveFindDestination')),
      ...nodes.filter(node => node.id !== binding?.node_id).map(node => option(node.id, node.name)),
    );
    const pinned = expectedPlacement?.destination;
    if (pinned) {
      if (![...destination.options].some(item => item.value === pinned.node)) {
        destination.append(option(pinned.node, pinned.name));
      }
      destination.value = pinned.node;
    }
    address.textContent = bindingControl.value;
  }

  async function check(includeExecution = false): Promise<void> {
    read?.abort();
    const run = new AbortController();
    read = run;
    const scope: ResourceWorkspaceMoveScope = {
      workspace: bindingControl.value,
      ...(destination.value && { destination_node: destination.value }),
      ...(includeExecution && { workspace_exec: true }),
    };
    result.replaceChildren(createSpinner({ size: 'sm', label: t('devicesPage.resources.checkingMove') }));
    const offerExecution = () => {
      if (includeExecution || !review) return;
      result.append(createButton({
        label: t('devicesPage.resources.moveIncludeExecution'), variant: 'secondary',
        onClick: () => { if (!run.signal.aborted) void check(true); },
      }));
    };
    const openReview = (request: ResourceCatalogReview, resume?: WorkspaceMoveContinuation) => {
      if (run.signal.aborted || !review) return;
      afterClose = () => resume ? review(request, resume) : review(request);
      dialog.close();
    };
    try {
      const advice = await load(scope, run.signal);
      if (run.signal.aborted) return;
      const move = checkedWorkspaceMove(advice, scope);
      if (expectedPlacement && (move.source.node !== expectedPlacement.source.node
          || move.source.path !== expectedPlacement.source.path
          || move.destination.path !== expectedPlacement.destination.path)) {
        result.replaceChildren(createAlert({
          variant: 'warning', title: t('devicesPage.resources.movePlacementChanged'),
        }).el, moveLocations(move), createButton({
          label: t('devicesPage.retry'), variant: 'secondary',
          onClick: () => {
            if (run.signal.aborted) return;
            expectedPlacement = undefined;
            void check(includeExecution);
          },
        }));
        return;
      }
      renderMoveResult(result, move, scope, review ? request => {
        const resume = request.operation === 'move_workspace' ? undefined : {
          scope: { ...scope, destination_node: move.destination.node },
          source: move.source,
          destination: move.destination,
        };
        openReview(request, resume);
      } : undefined, offerExecution);
    } catch (error) {
      if (run.signal.aborted) return;
      renderMoveError(result, error, () => { if (!run.signal.aborted) void check(includeExecution); });
      if (error instanceof ApiError && error.code === 'no_eligible_resource') offerExecution();
    }
  }

  bindingControl.addEventListener('change', () => {
    expectedPlacement = undefined;
    resetDestination();
    void check();
  });
  destination.addEventListener('change', () => {
    expectedPlacement = undefined;
    void check();
  });
  void dialog.open().then(() => {
    closed();
    afterClose?.();
  });
  resetDestination();
  void check(continuation?.scope.workspace_exec);
  return () => {
    afterClose = undefined;
    dialog.close();
  };
}

/** Continue the exact checked placement from chat with its original inputs. */
export function openWorkspaceMoveRecheck(
  load: NonNullable<DevicesClient['recheckWorkspaceMove']>,
  recheck: WorkspaceMoveRecheck,
  isCurrent: () => boolean,
  review: (request: ResourceCatalogReview) => void,
): void {
  if (!isCurrent()) return;
  const result = el('div', 'ui-stack');
  result.setAttribute('aria-live', 'polite');
  const body = el('div', 'ui-stack');
  body.append(el('code', 'resource-catalog__address', recheck.workspace_move.workspace), result);
  const controller = new AbortController();
  let afterClose: (() => void) | undefined;
  const dialog = createDialog({
    title: t('devicesPage.resources.checkMove'), body,
    actions: [{ id: 'close', label: t('common.close') }],
    onClose: () => { controller.abort(); },
  });
  const closeIfDetached = () => { if (!isCurrent()) dialog.close(); };
  window.addEventListener('hashchange', closeIfDetached, { signal: controller.signal });
  window.addEventListener('popstate', closeIfDetached, { signal: controller.signal });
  void dialog.open().then(() => { if (isCurrent()) afterClose?.(); });

  async function check(): Promise<void> {
    if (controller.signal.aborted || !isCurrent()) return;
    result.replaceChildren(createSpinner({ size: 'sm', label: t('devicesPage.resources.checkingMove') }));
    try {
      const advice = await load(recheck, controller.signal);
      if (controller.signal.aborted) return;
      if (!isCurrent()) { dialog.close(); return; }
      const move = checkedWorkspaceMove(advice, recheck.workspace_move);
      renderMoveResult(result, move, recheck.workspace_move, request => {
        if (controller.signal.aborted || !isCurrent()) return;
        afterClose = () => review(request);
        dialog.close();
      });
    } catch (error) {
      if (controller.signal.aborted) return;
      if (!isCurrent()) { dialog.close(); return; }
      renderMoveError(result, error, () => void check());
    }
  }
  void check();
}
