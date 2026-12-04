/** A single server-backed confirmation view used by the resource page and chat. */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner } from '../../ui';
import { el } from './dom';
import { colabSpecLabel } from './colab';
import type { DevicesStore } from './live';
import type { ResourceChange } from './model';

const settlementLabel = {
  awaiting_confirmation: 'devicesPage.change.awaiting',
  applying: 'devicesPage.change.applying',
  applied: 'devicesPage.change.applied',
  revision_changed: 'devicesPage.change.revisionChanged',
  needs_reconciliation: 'devicesPage.change.reconcile',
  colab_offered: 'devicesPage.colab.offer',
  colab_failed: 'devicesPage.colab.failed',
} as const;

export function openResourceChange(
  store: DevicesStore, id: string, closed: () => void, openColabInChat?: (allocationId: string) => void,
): () => void {
  const body = el('div', 'ui-stack');
  const dialog = createDialog({ title: t('devicesPage.change.review'), body,
    actions: [{ id: 'close', label: t('common.close') }] });
  const controller = new AbortController();
  let disposed = false;
  let current: ResourceChange | null = null;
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
    if (intent.operation === 'prepare_colab') {
      renderColab(current);
      return;
    }
    if (intent.operation === 'move_workspace' || intent.operation === 'rollback_workspace') {
      renderWorkspaceMigration(current);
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
    const status = el('p', 'devices-muted', t(settlementLabel[current.state]));
    status.setAttribute('role', 'status');
    body.append(status);
    const reviewable = current.state === 'awaiting_confirmation' || current.state === 'applying';
    if (!reviewable) return;
    body.append(el('p', 'devices-muted', t(intent.operation === 'register_ssh' && intent.workspace_root
      ? 'devicesPage.change.readOnly' : 'devicesPage.change.registrationOnly')));
    if (current.can_confirm && store.client.confirmResourceChange) {
      body.append(createButton({
        label: t(current.state === 'applying' || error ? 'devicesPage.retry' : 'devicesPage.wizard.confirm'),
        variant: 'primary', disabled: busy, onClick: () => void confirm(),
      }));
    } else {
      body.append(el('p', 'devices-muted', t('devicesPage.change.adminOnly')));
    }
  }

  function renderWorkspaceMigration(change: ResourceChange): void {
    const intent = change.preview.intent;
    if (intent.operation !== 'move_workspace' && intent.operation !== 'rollback_workspace') return;
    const migration = change.workspace_migration;
    const moving = intent.operation === 'move_workspace';
    body.append(el('h3', '', t(moving ? 'devicesPage.change.moveWorkspace' : 'devicesPage.change.rollbackWorkspace')));
    const rows: [string, string][] = [];
    if (migration) {
      rows.push(
        [t('devicesPage.resources.workspace'), migration.workspace_id],
        [t('devicesPage.change.workspaceBinding'), migration.alias],
        [t('devicesPage.change.workspaceSource'), migration.source_resource],
        [t('devicesPage.change.workspaceTarget'), migration.target_resource],
        [t('devicesPage.change.workspaceBytes'), new Intl.NumberFormat(undefined, { style: 'unit', unit: 'byte' }).format(migration.version.bytes)],
      );
    } else if (moving) {
      rows.push([t('devicesPage.resources.workspace'), intent.workspace_id]);
      if (intent.alias) rows.push([t('devicesPage.change.workspaceBinding'), intent.alias]);
      rows.push([t('devicesPage.change.workspaceTarget'), intent.target_resource_id]);
    } else {
      rows.push([t('devicesPage.change.workspaceMoveId'), intent.change_id]);
    }
    const facts = el('dl', 'devices-drawer__facts');
    for (const [label, value] of rows) {
      const row = el('div', 'devices-drawer__fact');
      row.append(el('dt', '', label), el('dd', '', value));
      facts.append(row);
    }
    body.append(facts);
    const status = el('p', 'devices-muted', t(settlementLabel[change.state]));
    status.setAttribute('role', 'status');
    body.append(status);
    if (migration?.reason) body.append(createAlert({ variant: 'warning', title: migration.reason }).el);
    if (change.state !== 'awaiting_confirmation' && change.state !== 'applying') return;
    body.append(el('p', 'devices-muted', t(moving ? 'devicesPage.change.workspaceMoveReview' : 'devicesPage.change.workspaceRollbackReview')));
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
      if (current.preview.intent.operation === 'prepare_colab' && current.can_confirm) {
        if (current.state === 'awaiting_confirmation' && store.client.prepareResourceChange) {
          render();
          current = await store.client.prepareResourceChange(id);
        } else if (current.state === 'applying') {
          await confirm();
        }
      }
    } catch (failure) {
      if (disposed) return;
      error = failure instanceof Error ? failure.message : String(failure);
    }
    render();
  }

  async function confirm(): Promise<void> {
    if (busy || !store.client.confirmResourceChange) return;
    busy = true;
    error = '';
    render();
    try {
      current = await store.client.confirmResourceChange(id);
      if (current.state === 'applied') void store.refresh();
    } catch (failure) {
      if (disposed) return;
      error = failure instanceof Error ? failure.message : String(failure);
      if (current?.preview.intent.operation === 'prepare_colab' && store.client.resourceChange) {
        try { current = await store.client.resourceChange(id, controller.signal); } catch { /* Keep the last confirmed status. */ }
      }
    } finally {
      busy = false;
      render();
    }
  }

  void dialog.open().then(() => { if (!disposed) closed(); });
  void load();
  return () => {
    disposed = true;
    controller.abort();
    dialog.close();
  };
}
