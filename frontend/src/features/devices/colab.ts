/** Google authorization and live managed compute, reached from Resources. */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';

import type { ColabSpec } from './model';

export interface ColabInventory {
  configured: boolean;
  connected: boolean;
  reconnect?: boolean;
  runtimes?: { name: string; runtimeSpec: ColabSpec; version: string }[];
  runtime_specs?: { key: ColabSpec; eligible: boolean }[];
}

export function colabSpecLabel(spec: ColabSpec): string {
  const compute = spec.variant.replace(/^VARIANT_/, '');
  const accelerator = spec.accelerator !== 'NONE' ? spec.accelerator : '';
  const shape = spec.shape === 'SHAPE_HIGHMEM' ? t('devicesPage.colab.highMemory') : '';
  return [compute, accelerator, shape].filter(Boolean).join(' · ');
}

export function openColab(
  client: DevicesClient, bounced: boolean, closed: () => void, review?: (id: string) => void,
): () => void {
  const body = el('div', 'ui-stack');
  const dialog = createDialog({ title: 'Google Colab', body,
    actions: [{ id: 'close', label: t('common.close') }] });
  const controller = new AbortController();
  let inventory: ColabInventory | undefined;
  let loading = false;
  let navigating = false;
  let error = bounced ? t('devicesPage.colab.authorizationFailed') : '';

  function render(): void {
    if (controller.signal.aborted) return;
    body.replaceChildren();
    if (error) body.append(createAlert({ variant: 'error', title: error }).el);
    if (loading) {
      body.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
      return;
    }
    if (!inventory) {
      body.append(createButton({ label: t('devicesPage.retry'), onClick: () => void load() }));
      return;
    }
    if (!inventory.configured) {
      body.append(createAlert({ variant: 'info', title: t('devicesPage.colab.setup') }).el);
      return;
    }
    if (!inventory.connected) {
      body.append(createButton({
        label: t(inventory.reconnect ? 'devicesPage.colab.reconnect' : 'devicesPage.colab.connect'),
        variant: 'primary', disabled: navigating, onClick: () => void authorize(),
      }));
      return;
    }

    body.append(el('h3', '', t('devicesPage.colab.runtimes')));
    const runtimes = inventory.runtimes ?? [];
    if (runtimes.length) {
      const list = el('ul', 'resource-catalog__facts');
      list.append(...runtimes.map(({ name, runtimeSpec }) => el('li', '', `${name} · ${colabSpecLabel(runtimeSpec)}`)));
      body.append(list);
    } else {
      body.append(el('p', 'devices-muted', t('devicesPage.colab.noRuntimes')));
    }
    const specs = (inventory.runtime_specs ?? []).filter(spec => spec.eligible);
    if (specs.length) {
      body.append(el('h3', '', t('devicesPage.colab.specs')));
      const list = el('ul', 'resource-catalog__facts');
      list.append(...specs.map(({ key }) => el('li', '', colabSpecLabel(key))));
      body.append(list);
    }
    const actions = el('div', 'ui-row ui-row--wrap');
    if (client.createResourceChange && review) {
      actions.append(createButton({ label: t('devicesPage.colab.use'), variant: 'primary',
        onClick: () => void requestCompute() }));
    }
    actions.append(
      createButton({ label: t('devicesPage.colab.refresh'), variant: 'secondary', onClick: () => void load() }),
      createButton({ label: t('devicesPage.colab.disconnect'), variant: 'ghost', onClick: () => void disconnect() }),
    );
    body.append(actions);
  }

  function message(failure: unknown): string {
    return failure instanceof Error ? failure.message : t('devicesPage.resources.unavailable');
  }

  async function load(initial = false): Promise<void> {
    if (!initial) error = '';
    loading = true;
    render();
    try {
      if (!client.colabInventory) throw new Error(t('devicesPage.resources.unavailable'));
      inventory = await client.colabInventory(controller.signal);
    } catch (failure) {
      inventory = undefined;
      error = message(failure);
    } finally {
      loading = false;
      render();
    }
  }

  async function authorize(): Promise<void> {
    if (navigating || !client.authorizeColab) return;
    navigating = true;
    error = '';
    render();
    try {
      const url = new URL((await client.authorizeColab()).authorization_url);
      if (url.origin !== 'https://accounts.google.com' || url.pathname !== '/o/oauth2/v2/auth') {
        throw new Error(t('devicesPage.colab.authorizationFailed'));
      }
      if (!controller.signal.aborted) window.location.assign(url.href);
    } catch (failure) {
      error = message(failure);
      navigating = false;
      render();
    }
  }

  async function requestCompute(): Promise<void> {
    if (loading || !client.createResourceChange || !review) return;
    loading = true;
    error = '';
    render();
    try {
      const change = await client.createResourceChange({ operation: 'prepare_colab' });
      if (!controller.signal.aborted) review(change.id);
    } catch (failure) {
      error = message(failure);
    } finally {
      loading = false;
      render();
    }
  }

  async function disconnect(): Promise<void> {
    if (loading || !client.disconnectColab) return;
    loading = true;
    error = '';
    render();
    try {
      await client.disconnectColab();
      inventory = { configured: true, connected: false };
    } catch (failure) {
      error = message(failure);
    } finally {
      loading = false;
      render();
    }
  }

  void dialog.open().then(() => { if (!controller.signal.aborted) closed(); });
  void load(true);
  return () => {
    controller.abort();
    dialog.close();
  };
}
