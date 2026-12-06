/** A single server-backed confirmation view used by the resource page and chat. */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner } from '../../ui';
import { el } from './dom';
import { colabSpecLabel } from './colab';
import type { DevicesStore } from './live';
import type { ResourceChange, ResourceChangeDraftRequest } from './model';

export async function prepareResourceChange(
  store: DevicesStore, request: ResourceChangeDraftRequest,
): Promise<ResourceChange> {
  const create = store.client.createResourceChange;
  if (!create) throw new Error(t('devicesPage.resources.unavailable'));
  const review = await create(request);
  if (!/^rch-[a-f0-9]{32}$/.test(review.id)) throw new Error(t('devicesPage.resources.unavailable'));
  return review;
}

const settlementLabel = {
  awaiting_confirmation: 'devicesPage.change.awaiting',
  model_endpoint_reviewed: 'devicesPage.change.awaiting',
  applying: 'devicesPage.change.applying',
  applied: 'devicesPage.change.applied',
  revision_changed: 'devicesPage.change.revisionChanged',
  needs_reconciliation: 'devicesPage.change.reconcile',
  colab_offered: 'devicesPage.colab.offer',
  colab_failed: 'devicesPage.colab.failed',
} as const;

interface ResourceReviewActions {
  replaceReview?: (id: string) => Promise<ResourceChange>;
  draftFollowup?: (review: ResourceChange) => () => void;
  returnToPreflight?: true;
}

export function openResourceChange(
  store: DevicesStore, id: string, closed: (applied?: true) => void, openColabInChat?: (allocationId: string) => void,
  initial?: ResourceChange,
  actions?: ResourceReviewActions,
): () => void {
  const body = el('div', 'ui-stack');
  const dialog = createDialog({ title: t('devicesPage.change.review'), body,
    actions: [{ id: 'close', label: t('common.close') }] });
  const controller = new AbortController();
  let disposed = false;
  let current: ResourceChange | null = initial ?? null;
  let busy = false;
  let error = '';

  function render(): void {
    if (disposed) return;
    body.replaceChildren();
    if (error) body.append(createAlert({ variant: 'error', title: error }).el);
    if (!current) {
      if (!error) body.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
      else body.append(createButton({ label: t('devicesPage.retry'), onClick: () => void load() }));
      return;
    }
    const { intent } = current.preview;
    if (intent.operation === 'approve_command_access') {
      for (const item of intent.changes) {
        const description = renderAccessDetails(item);
        if (description == null) return;
        body.append(el('p', 'devices-muted', description));
      }
      renderApproval(current);
      return;
    }
    if (intent.operation === 'move_workspace' || intent.operation === 'rollback_workspace') {
      renderWorkspaceMigration(current);
      return;
    }
    const access = renderAccessDetails(current);
    if (access !== undefined) {
      if (access !== null) renderApproval(current, access);
      return;
    }
    if (intent.operation === 'set_workspace_requirements') {
      const { runtimes = [], services = {} } = intent.workspace_requirements;
      const serviceRows = Object.entries(services);
      body.append(el('h3', '', t('devicesPage.change.workspaceRequirements')));
      renderFacts([
        [t('devicesPage.resources.workspace'), intent.workspace],
        ...(runtimes.length ? [[t('devicesPage.fabric.runtimes'), runtimes.join(', ')] as [string, string]] : []),
        ...serviceRows.map(([name, address]): [string, string] => [name, address]),
      ]);
      renderApproval(current, t(runtimes.length || serviceRows.length
        ? 'devicesPage.change.workspaceRequirementsReview' : 'devicesPage.change.workspaceRequirementsClear'));
      return;
    }
    if (intent.operation === 'register_workspace') {
      body.append(el('h3', '', t('devicesPage.change.registerWorkspace')));
      renderFacts([
        [t('devicesPage.wizard.name'), intent.name],
        ...(intent.native ? [[t('devicesPage.drawer.colDevice'), current.preview.node_name ?? intent.native.node_id] as [string, string]] : []),
        [t('devicesPage.fabric.sshRootPath'), intent.workspace_root],
        ...(current.preview.address ? [[t('devicesPage.change.workspaceBinding'), current.preview.address] as [string, string]] : []),
      ]);
      const access = t(intent.workspace_write ? 'devicesPage.change.readWrite' : 'devicesPage.change.readOnly');
      renderApproval(current, intent.workspace_exec ? `${access} ${t('devicesPage.tierLong.exec')}` : access);
      return;
    }
    if (intent.operation === 'share_public_site' || intent.operation === 'revoke_public_site') {
      const sharing = intent.operation === 'share_public_site';
      body.append(el('h3', '', t(sharing ? 'devicesPage.change.sharePublicSite' : 'devicesPage.change.revokePublicSite')));
      renderFacts([[t('devicesPage.change.publicSiteUrl'), intent.endpoint]]);
      const summary = t(sharing
        ? intent.follow_delegated_providers
          ? 'devicesPage.change.followDelegatedSiteReview'
          : 'devicesPage.change.sharePublicSiteReview'
        : 'devicesPage.change.revokePublicSiteReview');
      renderApproval(current, sharing && intent.paired_nodes ? `${summary} ${t('devicesPage.change.shareWithPairedNodes')}` : summary);
      return;
    }
    if (intent.operation === 'prepare_colab') {
      renderColab(current);
      return;
    }
    if (intent.operation === 'move_model_endpoint' || intent.operation === 'rollback_model_endpoint') {
      renderModelEndpoint(current);
      return;
    }
    if (intent.operation === 'move_named_service' || intent.operation === 'move_service' || intent.operation === 'rollback_service') {
      renderServiceEndpoint(current);
      return;
    }
    if (intent.operation === 'deploy_oci_service') {
      renderOciService(current);
      return;
    }
    if (intent.operation !== 'register_ssh' && intent.operation !== 'register_service') {
      body.append(createAlert({ variant: 'error', title: t('devicesPage.change.reconcile') }).el);
      return;
    }
    body.append(el('h3', '', intent.operation === 'register_ssh'
      ? t('devicesPage.fabric.addSshTitle') : t('devicesPage.change.registerService')));
    const facts = el('dl', 'devices-drawer__facts');
    function fact(label: string, value: string): void {
      const row = el('div', 'devices-drawer__fact');
      row.append(el('dt', '', label), el('dd', '', value));
      facts.append(row);
    }
    if (intent.operation === 'register_ssh') {
      fact(t('devicesPage.fabric.sshHost'), intent.host);
      fact(t('devicesPage.fabric.sshUser'), intent.user);
      fact(t('devicesPage.fabric.sshPort'), String(intent.port ?? 22));
      fact(t('devicesPage.fabric.sshHostKey'), intent.host_key_sha256);
      fact(t('devicesPage.fabric.sshKnownHosts'), intent.known_hosts ?? t('devicesPage.change.defaultTrust'));
      if (intent.workspace_root) fact(t('devicesPage.fabric.sshRootPath'), intent.workspace_root);
    } else {
      fact(t('devicesPage.change.serviceUrl'), intent.endpoint);
    }
    fact(t('devicesPage.wizard.name'), intent.name || (intent.operation === 'register_ssh' ? intent.host : ''));
    body.append(facts);
    renderApproval(current, t(intent.operation === 'register_ssh' && intent.workspace_root
      ? (intent.workspace_write ? 'devicesPage.change.readWrite' : 'devicesPage.change.readOnly')
      : 'devicesPage.change.registrationOnly'));
  }

  function renderWorkspaceMigration(change: ResourceChange): void {
    const intent = change.preview.intent;
    if (intent.operation !== 'move_workspace' && intent.operation !== 'rollback_workspace') return;
    const migration = change.workspace_migration;
    const moving = intent.operation === 'move_workspace';
    body.append(el('h3', '', t(moving ? 'devicesPage.change.moveWorkspace' : 'devicesPage.change.rollbackWorkspace')));
    const rows: [string, string][] = [];
    const review = change.workspace_move_review;
    if (review) {
      rows.push(
        [t('devicesPage.resources.workspace'), review.workspace_name],
        [t('devicesPage.change.workspaceBinding'), review.address],
        [t('devicesPage.change.workspaceSource'), review.source.name + ' · ' + review.source.path],
        [t('devicesPage.change.workspaceTarget'), review.destination.name + ' · ' + review.destination.path],
      );
    } else if (migration) {
      rows.push(
        [t('devicesPage.resources.workspace'), migration.workspace_id],
        [t('devicesPage.change.workspaceBinding'), migration.alias],
        [t('devicesPage.change.workspaceSource'), migration.source_resource],
        [t('devicesPage.change.workspaceTarget'), migration.target_resource],
      );
    } else if (moving) {
      rows.push([t('devicesPage.resources.workspace'), intent.workspace_id]);
      if (intent.alias) rows.push([t('devicesPage.change.workspaceBinding'), intent.alias]);
      rows.push([t('devicesPage.change.workspaceTarget'), intent.target_resource_id]);
    } else {
      rows.push([t('devicesPage.change.workspaceMoveId'), intent.change_id]);
    }
    if (migration) {
      const size = new Intl.NumberFormat(undefined, { style: 'unit', unit: 'byte' }).format(migration.version.bytes);
      rows.push([t('devicesPage.change.workspaceBytes'), size]);
    }
    renderFacts(rows);
    if (migration?.reason) body.append(createAlert({ variant: 'warning', title: migration.reason }).el);
    const description = t(moving ? 'devicesPage.change.workspaceMoveReview' : 'devicesPage.change.workspaceRollbackReview');
    const execution = change.workspace_execution_review ? renderAccessDetails(change) : undefined;
    renderApproval(change, [
      description,
      review?.register_destination ? t('devicesPage.change.workspaceMoveRegisterDestination') : undefined,
      execution,
    ].filter(Boolean).join(' '));
  }

  function renderServiceEndpoint(change: ResourceChange): void {
    const intent = change.preview.intent;
    if (intent.operation === 'move_named_service') {
      body.append(el('h3', '', t('devicesPage.change.moveService')));
      renderFacts([
        [t('devicesPage.change.httpServiceAddress'), change.preview.address ?? intent.service_id],
        ...intent.sources.map(([node, endpoint]): [string, string] => [
          t('devicesPage.change.workspaceSource'), `${node} · ${endpoint}`,
        ]),
        [t('devicesPage.change.workspaceTarget'), `${intent.destination} · ${intent.endpoint}`],
      ]);
      renderApproval(change, t('devicesPage.change.serviceMoveReview'));
      return;
    }
    if (intent.operation !== 'move_service' && intent.operation !== 'rollback_service') return;
    const movement = change.service_endpoint;
    const moving = intent.operation === 'move_service';
    body.append(el('h3', '', t(moving ? 'devicesPage.change.moveService' : 'devicesPage.change.rollbackService')));
    const rows: [string, string][] = [];
    if (movement) {
      rows.push(
        [t('devicesPage.resources.service'), movement.service_id],
        [t('devicesPage.change.workspaceSource'), movement.source],
        [t('devicesPage.change.workspaceTarget'), movement.target],
        [t('devicesPage.change.serviceReadiness'), movement.readiness_endpoint],
      );
    } else if (moving) {
      rows.push(
        [t('devicesPage.resources.service'), intent.service_id],
        [t('devicesPage.change.serviceUrl'), intent.endpoint],
      );
      if (intent.health_endpoint) rows.push([t('devicesPage.change.serviceReadiness'), intent.health_endpoint]);
    } else {
      rows.push([t('devicesPage.change.serviceMoveId'), intent.change_id]);
      if (intent.health_endpoint) rows.push([t('devicesPage.change.serviceReadiness'), intent.health_endpoint]);
    }
    renderFacts(rows);
    renderApproval(change, t('devicesPage.change.serviceMoveReview'));
  }

  function isModelMove(change: ResourceChange): boolean {
    const operation = change.preview.intent.operation;
    return operation === 'move_model_endpoint' || operation === 'rollback_model_endpoint';
  }

  function renderModelEndpoint(change: ResourceChange): void {
    const intent = change.preview.intent;
    if (intent.operation !== 'move_model_endpoint' && intent.operation !== 'rollback_model_endpoint') return;
    const moving = intent.operation === 'move_model_endpoint';
    body.append(el('h3', '', t(moving ? 'devicesPage.change.moveModelEndpoint' : 'devicesPage.change.rollbackModelEndpoint')));
    const rows: [string, string][] = [];
    const model = change.model_endpoint;
    if (model) {
      rows.push(
        [t('devicesPage.resources.model'), model.wire_model],
        [t('devicesPage.change.workspaceSource'), model.before.target.endpoint],
        [t('devicesPage.change.workspaceTarget'), model.after.target.endpoint],
        [t('devicesPage.change.modelCatalogEndpoint'), model.after.target.readiness],
      );
    } else if (moving) {
      rows.push([t('devicesPage.change.modelDeployment'), intent.deployment_id]);
      rows.push([t('devicesPage.change.modelConnection'), intent.target_connection_id]);
    } else {
      rows.push([t('devicesPage.change.serviceMoveId'), intent.change_id]);
    }
    renderFacts(rows);
    if (change.state === 'awaiting_confirmation') {
      if (change.can_confirm && error) {
        body.append(createButton({ label: t('devicesPage.retry'), onClick: () => void load() }));
      } else if (change.can_confirm) {
        body.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
      } else {
        body.append(el('p', 'devices-muted', t('devicesPage.change.adminOnly')));
      }
      return;
    }
    renderApproval(change, t('devicesPage.change.modelMoveReview'));
  }

  function renderOciService(change: ResourceChange): void {
    const intent = change.preview.intent;
    if (intent.operation !== 'deploy_oci_service') return;
    body.append(el('h3', '', t('devicesPage.change.deployOciService')));
    const rows: [string, string][] = [
      [t('devicesPage.wizard.name'), intent.spec.name],
      [t('devicesPage.change.ociImage'), intent.spec.image],
      [t('devicesPage.change.ociPort'), String(intent.spec.container_port)],
      [t('devicesPage.change.serviceReadiness'), intent.spec.readiness_path || '/'],
    ];
    const runtime = change.oci_service;
    if (runtime?.endpoint) rows.push([t('devicesPage.change.serviceUrl'), runtime.endpoint]);
    renderFacts(rows);
    if (runtime?.reason) body.append(createAlert({ variant: 'warning', title: runtime.reason }).el);
    renderApproval(change, t('devicesPage.change.ociReview'));
  }

  function renderAccessDetails(change: Pick<ResourceChange, 'preview' | 'workspace_execution_review'>): string | null | undefined {
    const { intent } = change.preview;
    if (intent.operation === 'enable_workspace_execution' || change.workspace_execution_review) {
      const review = change.workspace_execution_review;
      if (!review) {
        body.append(createAlert({ variant: 'error', title: t('devicesPage.change.reconcile') }).el);
        return null;
      }
      body.append(el('h3', '', t('devicesPage.tierLong.exec')));
      renderFacts([
        [t('devicesPage.drawer.colDevice'), change.preview.node_name ?? review.node_id],
        [t('devicesPage.fabric.sshRootPath'), review.path],
        ...review.addresses.map((address): [string, string] => [t('devicesPage.change.workspaceBinding'), address]),
      ]);
      return t('devicesPage.change.workspaceExecutionReview');
    }
    if (intent.operation === 'share_public_page' || intent.operation === 'revoke_public_page') {
      const sharing = intent.operation === 'share_public_page';
      body.append(el('h3', '', t(sharing ? 'devicesPage.change.sharePublicPage' : 'devicesPage.change.revokePublicPage')));
      renderFacts([[t('devicesPage.change.publicPageUrl'), intent.endpoint]]);
      const summary = t(sharing
        ? intent.follow_delegated_providers
          ? 'devicesPage.change.followDelegatedPageReview'
          : 'devicesPage.change.sharePublicPageReview'
        : 'devicesPage.change.revokePublicPageReview');
      return sharing && intent.paired_nodes ? `${summary} ${t('devicesPage.change.shareWithPairedNodes')}` : summary;
    }
    if (intent.operation === 'share_public_page_from_site') {
      body.append(el('h3', '', t('devicesPage.change.sharePublicPage')));
      const rows: [string, string][] = [[t('devicesPage.change.publicPageUrl'), intent.endpoint]];
      if (change.preview.site) rows.push([t('devicesPage.change.publicSiteUrl'), change.preview.site]);
      renderFacts(rows);
      const summary = t(intent.follow_delegated_providers
        ? 'devicesPage.change.followDelegatedPageFromSiteReview'
        : 'devicesPage.change.sharePublicPageFromSiteReview');
      return `${summary} ${t('devicesPage.change.shareWithPairedNodes')}`;
    }
    if (intent.operation === 'set_public_web_audience') {
      body.append(el('h3', '', t(intent.paired_nodes ? 'devicesPage.change.allowPairedWeb' : 'devicesPage.change.limitWebToHome')));
      renderFacts([[t(intent.scope === 'site' ? 'devicesPage.change.publicSiteUrl' : 'devicesPage.change.publicPageUrl'), intent.endpoint]]);
      return t(intent.paired_nodes ? 'devicesPage.change.shareWithPairedNodes' : 'devicesPage.change.limitWebToHomeReview');
    }
    if (intent.operation === 'extend_named_service_access') {
      body.append(el('h3', '', t('devicesPage.change.extendNamedServiceAccess')));
      renderFacts([
        [t('devicesPage.change.httpServiceAddress'), change.preview.address ?? intent.service_id],
        [t('devicesPage.change.serviceUrl'), intent.endpoint],
        [t('devicesPage.change.serviceRecipient'), intent.consumer],
        [t('devicesPage.change.serviceProviders'), intent.providers.join(', ')],
      ]);
      return t('devicesPage.change.extendNamedServiceAccessReview');
    }
    if (intent.operation === 'share_http_service' || intent.operation === 'revoke_http_service') {
      const sharing = intent.operation === 'share_http_service';
      body.append(el('h3', '', t(sharing ? 'devicesPage.change.shareHttpService' : 'devicesPage.change.revokeHttpService')));
      const rows: [string, string][] = [[t('devicesPage.change.httpServiceAddress'), change.preview.address ?? intent.service_id]];
      if (sharing) rows.push([t('devicesPage.change.serviceUrl'), intent.endpoint]);
      renderFacts(rows);
      const summary = t(sharing ? 'devicesPage.change.shareHttpServiceReview' : 'devicesPage.change.revokeHttpServiceReview');
      return sharing && intent.paired_nodes ? `${summary} ${t('devicesPage.change.shareWithPairedNodes')}` : summary;
    }
    if (intent.operation === 'share_tcp_service' || intent.operation === 'revoke_tcp_service') {
      const sharing = intent.operation === 'share_tcp_service';
      body.append(el('h3', '', t(sharing ? 'devicesPage.change.shareTcpService' : 'devicesPage.change.revokeTcpService')));
      const rows: [string, string][] = [[t('devicesPage.change.httpServiceAddress'), change.preview.address ?? intent.service_id]];
      if (sharing) rows.push([t('devicesPage.change.serviceUrl'), intent.endpoint]);
      renderFacts(rows);
      if (sharing) {
        const scope = [];
        if (intent.audience !== 'home_commands') scope.push(t('devicesPage.change.shareTcpServiceReview'));
        if (intent.audience && intent.audience !== 'paired_nodes') scope.push(t('devicesPage.change.shareTcpHomeReview'));
        return scope.join(' ');
      }
      return t('devicesPage.change.revokeTcpServiceReview');
    }
    return undefined;
  }

  function renderFacts(rows: readonly [string, string][]): void {
    const facts = el('dl', 'devices-drawer__facts');
    for (const [label, value] of rows) {
      const row = el('div', 'devices-drawer__fact');
      row.append(el('dt', '', label), el('dd', '', value));
      facts.append(row);
    }
    body.append(facts);
  }

  function renderApproval(change: ResourceChange, description?: string): void {
    const status = el('p', 'devices-muted', t(settlementLabel[change.state]));
    status.setAttribute('role', 'status');
    body.append(status);
    if (change.state === 'applied' && actions?.draftFollowup) {
      const draft = actions.draftFollowup;
      body.append(createButton({
        label: t('devicesPage.change.draftFollowup'), variant: 'primary', disabled: busy,
        onClick: () => {
          if (disposed || busy || current !== change) return;
          try {
            const focus = draft(change);
            dialog.close();
            focus();
          } catch (failure) {
            error = failure instanceof Error ? failure.message : String(failure);
            render();
          }
        },
      }));
      return;
    }
    if (change.state === 'revision_changed' && actions?.replaceReview) {
      body.append(createButton({
        label: t('devicesPage.retry'), variant: 'primary', disabled: busy,
        onClick: () => void refreshReview(change.id),
      }));
      return;
    }
    if (change.state !== 'awaiting_confirmation' && change.state !== 'model_endpoint_reviewed' && change.state !== 'applying') return;
    if (description) body.append(el('p', 'devices-muted', description));
    if (change.can_confirm && store.client.confirmResourceChange) {
      body.append(createButton({
        label: t(change.state === 'applying' || error ? 'devicesPage.retry' : 'devicesPage.wizard.confirm'),
        variant: 'primary', disabled: busy, onClick: () => void confirm(),
      }));
    } else {
      body.append(el('p', 'devices-muted', t('devicesPage.change.adminOnly')));
    }
  }

  function renderColab(change: ResourceChange): void {
    body.append(el('h3', '', 'Google Colab'));
    if (change.colab) {
      body.append(el('p', '', colabSpecLabel(change.colab.spec)));
      if (change.colab.runtime) body.append(el('p', '', change.colab.runtime));
      if (typeof change.colab.provider_code === 'number') {
        body.append(el('p', 'devices-muted', t('devicesPage.colab.providerCode', { code: String(change.colab.provider_code) })));
      }
    }
    const statusKey = change.colab?.outcome === 'reused' ? 'devicesPage.colab.reused'
      : change.colab?.outcome === 'created' ? 'devicesPage.colab.created'
      : change.state === 'applying' ? 'devicesPage.colab.pending'
      : change.state === 'awaiting_confirmation' ? 'devicesPage.colab.checking' : settlementLabel[change.state];
    const status = el('p', 'devices-muted', t(statusKey));
    status.setAttribute('role', 'status');
    body.append(status);
    if (change.colab?.runtime && change.state === 'applied' && openColabInChat) {
      body.append(createButton({
        label: t('devicesPage.resources.openInChat'), variant: 'primary',
        onClick: () => openColabInChat(change.id),
      }));
    } else if (!change.can_confirm && change.state !== 'applied' && change.state !== 'colab_failed') {
      body.append(el('p', 'devices-muted', t('devicesPage.change.adminOnly')));
    } else if (change.state === 'awaiting_confirmation' && error) {
      body.append(createButton({ label: t('devicesPage.retry'), onClick: () => void load() }));
    } else if (change.can_confirm && (change.state === 'colab_offered' || change.state === 'applying')) {
      body.append(createButton({
        label: t(change.state === 'applying' ? 'devicesPage.colab.checkStatus' : 'devicesPage.colab.create'),
        variant: 'primary', disabled: busy, onClick: () => void confirm(),
      }));
    }
  }

  async function load(): Promise<void> {
    error = '';
    render();
    try {
      if (!store.client.resourceChange) throw new Error(t('devicesPage.resources.unavailable'));
      current = await store.client.resourceChange(id, controller.signal);
      if ((current.preview.intent.operation === 'prepare_colab' || isModelMove(current)) && current.can_confirm) {
        if (current.state === 'awaiting_confirmation' && store.client.prepareResourceChange) {
          render();
          current = await store.client.prepareResourceChange(id);
        } else if (current.state === 'applying') {
          await confirm();
        }
      } else if (current.preview.intent.operation === 'deploy_oci_service'
          && current.state === 'applying' && current.can_confirm) {
        await confirm();
      }
    } catch (failure) {
      if (disposed) return;
      error = failure instanceof Error ? failure.message : String(failure);
    }
    render();
  }

  async function refreshReview(previousId: string): Promise<void> {
    const replaceReview = actions?.replaceReview;
    if (busy || !replaceReview || current?.id !== previousId) return;
    busy = true;
    error = '';
    render();
    try {
      const replacement = await replaceReview(previousId);
      if (!disposed) current = replacement;
    } catch (failure) {
      if (!disposed) error = failure instanceof Error ? failure.message : String(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function confirm(): Promise<void> {
    if (busy || !store.client.confirmResourceChange || !current) return;
    const reviewedId = current.id;
    busy = true;
    error = '';
    render();
    try {
      const intent = current?.preview.intent;
      const followsDelegation = (intent?.operation === 'share_public_page' || intent?.operation === 'share_public_site'
        || intent?.operation === 'share_public_page_from_site'
        || intent?.operation === 'approve_command_access') && intent.follow_delegated_providers;
      if (intent.operation === 'move_workspace' && current.workspace_execution_review) {
        current = await store.client.confirmResourceChange(reviewedId, { workspace_exec: true });
      } else if (followsDelegation) {
        current = await store.client.confirmResourceChange(reviewedId, true);
      } else {
        current = await store.client.confirmResourceChange(reviewedId);
      }
      if (current.state === 'applied') {
        void store.refresh();
        if (!disposed && current.id === reviewedId && actions?.returnToPreflight) dialog.close('applied');
      }
    } catch (failure) {
      if (disposed) return;
      error = failure instanceof Error ? failure.message : String(failure);
      if (current && (current.preview.intent.operation === 'prepare_colab' || isModelMove(current)) && store.client.resourceChange) {
        try { current = await store.client.resourceChange(reviewedId, controller.signal); } catch { /* Keep the last confirmed status. */ }
      }
    } finally {
      busy = false;
      render();
    }
  }

  void dialog.open().then(result => {
    if (disposed) return;
    if (result === 'applied') closed(true);
    else closed();
  });
  if (initial) render();
  else void load();
  return () => {
    disposed = true;
    controller.abort();
    dialog.close();
  };
}
