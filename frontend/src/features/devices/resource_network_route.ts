/** Owner-scoped route advice from the shared Resource Fabric planner. */
import { parseNetworkResourceReview } from '../../conversation/presentation/resource-review';
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createField, createSpinner } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';
import type { FabricResourceCenter } from './model';
import type { ResourceCatalogReview, ResourceCatalogSelection } from './resource_catalog';

export type OpenResourceRouteCheck = (resource: ResourceCatalogSelection, focusKey: string) => void;

export function openResourceRouteCheck(
  load: NonNullable<DevicesClient['resourceNetworkRoute']>,
  center: Pick<FabricResourceCenter, 'nodes' | 'workspaces'>,
  resource: ResourceCatalogSelection & { address: string },
  closed: () => void,
  review?: (request: ResourceCatalogReview) => void,
): () => void {
  const names = new Map(center.nodes.map(node => [node.id, node.name]));
  const sources = [{ value: '', label: names.get('home') ?? 'Home' }];
  for (const workspace of center.workspaces) {
    for (const binding of workspace.bindings) {
      if (!binding.uri && workspace.bindings.length > 1 && !binding.primary) continue;
      sources.push({
        value: binding.uri ?? workspace.id,
        label: workspace.bindings.length > 1 ? workspace.name + ' · ' + binding.alias : workspace.name,
      });
    }
  }
  const source = createField({ label: t('devicesPage.resources.routeFrom'), choices: sources });
  const control = source.control as HTMLSelectElement;
  const result = el('div', 'ui-stack');
  result.setAttribute('aria-live', 'polite');
  const body = el('div', 'ui-stack');
  body.append(el('code', 'resource-catalog__address', resource.address), source.el, result);
  let read: AbortController | undefined;
  let afterClose: (() => void) | undefined;
  const dialog = createDialog({
    title: t('devicesPage.resources.checkRoute'), body,
    actions: [{ id: 'close', label: t('common.close') }],
    onClose: () => read?.abort(),
  });

  const check = async () => {
    read?.abort();
    const run = new AbortController();
    read = run;
    const workspace = control.value || undefined;
    result.replaceChildren(createSpinner({ size: 'sm', label: t('devicesPage.resources.checkingRoute') }));
    try {
      const advice = await load({ network: resource.address, ...(workspace && { workspace }) }, run.signal);
      if (run.signal.aborted) return;
      if (advice.evidence !== 'authorized_resource_placement' || !advice.network) {
        throw new Error(t('devicesPage.resources.unavailable'));
      }
      const route = advice.network;
      if (route.mode === 'service_relay' && typeof route.provider === 'string') {
        result.replaceChildren(createAlert({
          variant: 'success',
          title: t('devicesPage.resources.routeUsing', { node: names.get(route.provider) ?? route.provider }),
        }).el);
        if (route.protocol) result.append(el('span', 'ui-badge', route.protocol.toUpperCase()));
      } else if (route.state === 'approval_required') {
        result.replaceChildren(createAlert({ variant: 'warning', title: t('devicesPage.resources.routeApproval') }).el);
        const access = parseNetworkResourceReview(route);
        if (access && review) {
          const openReview = (selected: () => ResourceCatalogReview | undefined) => createButton({
            label: t('devicesPage.change.review'), variant: 'primary',
            onClick: () => {
              if (run.signal.aborted) return;
              const request = selected();
              if (!request) return;
              afterClose = () => review(request);
              dialog.close();
            },
          });
          if ('request' in access) {
            result.append(openReview(() => access.request));
          } else if (access.prompt === 'tool.chooseNamedServiceEndpoint') {
            const target = createField({
              label: t('devicesPage.change.serviceUrl'),
              choices: [
                { value: '', label: t(access.prompt) },
                ...access.choices.map((choice, index) => ({ value: String(index + 1), label: choice.endpoint })),
              ],
            });
            const endpoint = target.control as HTMLSelectElement;
            const action = openReview(() => access.choices[endpoint.selectedIndex - 1]?.request);
            action.disabled = true;
            endpoint.addEventListener('change', () => { action.disabled = !endpoint.value; });
            result.append(target.el, action);
          }
        }
      } else {
        throw new Error(t('devicesPage.resources.unavailable'));
      }
    } catch (error) {
      if (run.signal.aborted) return;
      result.replaceChildren(createAlert({
        variant: 'warning', title: t('devicesPage.resources.routeUnavailable'),
        ...(error instanceof Error && { body: error.message }),
      }).el, createButton({ label: t('devicesPage.retry'), variant: 'secondary', onClick: () => void check() }));
    }
  };
  control.addEventListener('change', () => void check());
  void dialog.open().then(() => {
    closed();
    afterClose?.();
  });
  void check();
  return () => dialog.close();
}
