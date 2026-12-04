/** A single server-backed confirmation view used by the resource page and chat. */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner } from '../../ui';
import { el } from './dom';
import type { DevicesStore } from './live';
import type { ResourceChange } from './model';

const settlementLabel = {
  awaiting_confirmation: 'devicesPage.change.awaiting',
  applying: 'devicesPage.change.applying',
  applied: 'devicesPage.change.applied',
  revision_changed: 'devicesPage.change.revisionChanged',
  needs_reconciliation: 'devicesPage.change.reconcile',
} as const;

export function openResourceChange(store: DevicesStore, id: string, closed: () => void): () => void {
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

  async function load(): Promise<void> {
    error = '';
    render();
    try {
      if (!store.client.resourceChange) throw new Error(t('devicesPage.resources.unavailable'));
      current = await store.client.resourceChange(id, controller.signal);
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
