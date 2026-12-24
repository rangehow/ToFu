/** Google Colab connection, BYO setup and live runtime console. */
import { byoForm, copyRow, issueFrom, newDraft, recovery, type ColabIssue } from './colab-setup';
import { waitForColab, type ColabMode } from './colab-oauth';
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner, toast } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';
import type { ColabSpec } from './model';

export interface ColabActiveAllocation {
  id: string;
  outcome: string;
  runtime: { name: string; runtimeSpec: ColabSpec; version: string };
}

export interface ColabWaitingAllocation {
  id: string;
  spec: ColabSpec;
}

export interface ColabInventory {
  mode?: ColabMode;
  builtin_available?: boolean;
  byo_configured?: boolean;
  byo_client_id_preview?: string;
  shared_google_client?: boolean;
  client_source?: string;
  gdrive_connected?: boolean;
  account_email?: string | null;
  granted_scopes?: string[];
  inventory_warning?: string;
  project_id?: string;
  flow_id?: string;
  pending?: boolean;
  oauth_error?: ColabIssue;
  configured: boolean;
  connected: boolean;
  reconnect?: boolean;
  suggested_redirect_uri?: string;
  redirect_uri?: string;
  client_id_preview?: string;
  runtimes?: { name: string; runtimeSpec: ColabSpec; version: string }[];
  runtime_specs?: { key: ColabSpec; eligible: boolean }[];
  active_allocations?: ColabActiveAllocation[];
  waiting_allocations?: ColabWaitingAllocation[];
}

export interface ColabConfigPayload {
  google_json?: string;
  project_id?: string;
  client_id?: string;
  client_secret?: string;
  redirect_uri?: string;
}

export interface ColabConfigResult {
  configured: boolean;
  redirect_uri: string;
  client_id_preview: string;
}

export interface ColabAllocationResult {
  allocation_id: string;
  state: 'ready' | 'creating' | 'failed' | 'offered' | 'waiting';
  outcome?: string;
  operation?: string;
  provider_code?: number;
  runtime?: { name: string; runtimeSpec: ColabSpec; version: string };
  spec?: ColabSpec;
}

export function colabSpecLabel(spec: ColabSpec): string {
  const compute = spec.variant.replace(/^VARIANT_/, '');
  const accelerator = spec.accelerator !== 'NONE' ? spec.accelerator : '';
  const shape = spec.shape === 'SHAPE_HIGHMEM' ? t('devicesPage.colab.highMemory') : '';
  return [compute, accelerator, shape].filter(Boolean).join(' · ');
}

function defaultRedirectUri(): string {
  const origin = window.location.origin;
  const base = /^https?:\/\//.test(origin)
    ? origin + window.location.pathname.replace(/\/(?:index\.html)?$/, '')
    : 'http://localhost:15000';
  return `${base}/api/v4/resources/colab/oauth/callback`;
}

export function openColab(
  client: DevicesClient,
  bounced: boolean,
  closed: () => void,
  review?: (id: string) => void,
  onUseInChat?: (allocationId?: string) => void,
): () => void {
  const body = el('div', 'rh-colab');
  const dialog = createDialog({
    title: 'Google Colab',
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-colab-dialog');
  const controller = new AbortController();

  let inventory: ColabInventory | undefined;
  let loading = false;
  let busy = false;
  let editingConfig = false;
  let advanced = false;
  let includeDrive = true;
  let draft = newDraft();
  let issue: ColabIssue | undefined;
  let waiting: AbortController | undefined;
  let expectedUri = '';
  let selectedSpec: ColabSpec | null = null;
  let latestAllocation: ColabAllocationResult | null = null;
  let error = '';
  let releasing = '';
  let cancelling = '';

  function resetError() { error = ''; issue = undefined; }

  function connectButton(mode: ColabMode) {
    return createButton({
      label: mode === 'builtin' ? t('devicesPage.colab.builtinConnect')
        : t(inventory?.reconnect ? 'devicesPage.colab.reconnect' : 'devicesPage.colab.connect'),
      variant: 'primary', disabled: busy || !client.authorizeColab,
      onClick: () => void authorize(mode),
    });
  }

  function setup(current: ColabInventory) {
    const builtin = current.builtin_available;
    if (builtin) {
      const card = el('div', 'rh-colab__connect-card');
      card.append(el('p', 'rh-colab__lead', t('devicesPage.colab.guiIntro')), connectButton('builtin'));
      const toggle = createButton({
        label: t('devicesPage.colab.advanced'), variant: 'ghost', size: 'sm', disabled: busy,
        onClick: () => { advanced = !advanced; editingConfig = false; resetError(); render(); },
      });
      toggle.classList.add('rh-colab__advanced');
      toggle.setAttribute('aria-expanded', String(advanced));
      if (!advanced) body.append(card);
      body.append(toggle);
      if (!advanced) return;
    }
    const configured = current.byo_configured ?? (!builtin && current.configured);
    if (configured && !editingConfig) {
      const card = el('div', 'rh-colab__connect-card');
      const preview = current.byo_client_id_preview || current.client_id_preview;
      const leadKey = current.client_source === 'gdrive' || current.shared_google_client
        ? 'devicesPage.colab.sharedReadyToConnect'
        : 'devicesPage.colab.readyToConnect';
      card.append(el('p', 'rh-colab__lead', t(leadKey)));
      if (preview) card.append(el('code', 'devices-muted', [current.project_id, preview].filter(Boolean).join(' · ')));
      if (current.project_id) card.append(el('span', 'devices-muted', t('devicesPage.colab.autoEnable')));
      if (!current.gdrive_connected) {
        const combineWrap = el('label', 'rh-form__check');
        const combineCheck = document.createElement('input');
        combineCheck.type = 'checkbox';
        combineCheck.checked = includeDrive;
        combineCheck.disabled = busy;
        combineCheck.addEventListener('change', () => { includeDrive = combineCheck.checked; });
        combineWrap.append(combineCheck, el('span', '', t('devicesPage.colab.includeDriveScope')));
        card.append(combineWrap);
      }
      const actions = el('div', 'rh-colab__actions');
      actions.append(connectButton('custom_byo'), createButton({
        label: t('devicesPage.colab.editConfig'), variant: 'ghost', disabled: busy,
        onClick: () => { editingConfig = true; resetError(); render(); },
      }));
      card.append(actions);
      body.append(card);
    } else {
      const uri = current.suggested_redirect_uri || defaultRedirectUri();
      body.append(byoForm(draft, uri, busy || !client.configureColab, payload => void saveConfig(payload), render));
    }
    if (editingConfig && (configured || current.connected)) {
      body.append(createButton({ label: t('devicesPage.cancel'), variant: 'ghost', disabled: busy,
        onClick: () => { editingConfig = false; draft = newDraft(); resetError(); render(); } }));
    }
  }

  function render(): void {
    if (controller.signal.aborted) return;
    body.replaceChildren();
    if (issue) body.append(recovery(issue, () => void load()));
    if (error) body.append(createAlert({ variant: 'error', title: error }).el);
    if (loading && !inventory) {
      body.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
      return;
    }
    if (loading && inventory) {
      body.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }));
    }
    if (waiting) {
      body.append(el('p', 'rh-colab__lead', t('devicesPage.colab.waiting')), copyRow(expectedUri),
        createButton({ label: t('devicesPage.cancel'), variant: 'ghost', onClick: () => waiting?.abort() }));
      return;
    }
    if (issue?.code === 'COLAB_API_DISABLED' && inventory) {
      body.append(createButton({ label: t('devicesPage.colab.disconnect'), variant: 'ghost',
        disabled: busy, onClick: () => void disconnect() }));
      return;
    }
    if (!inventory) {
      return;
    }
    if (!inventory.connected || editingConfig) {
      setup(inventory);
      return;
    }

    if (inventory.inventory_warning) {
      body.append(createAlert({ variant: 'warning', title: inventory.inventory_warning }).el);
    }

    // Connected view: zero-approval 1-click GPU launch + live runtimes + Agent readiness
    const banner = el('div', 'rh-colab__connected-banner');
    banner.append(
      el('span', 'rh-colab__dot'),
      el('div', 'rh-colab__connected-copy'),
    );
    const connectedTitle = inventory.account_email
      ? `${t('devicesPage.colab.agentReadyTitle')} · ${inventory.account_email}`
      : t('devicesPage.colab.agentReadyTitle');
    banner.lastElementChild?.append(
      el('strong', '', connectedTitle),
      el('span', 'devices-muted', inventory.gdrive_connected
        ? t('devicesPage.colab.sharedWithDriveDesc')
        : t('devicesPage.colab.agentReadyDesc')),
    );
    body.append(banner);

    const runtimes = inventory.runtimes ?? [];
    const activeAllocs = inventory.active_allocations ?? [];
    const waitingAllocs = inventory.waiting_allocations ?? [];
    const runtimesSection = el('section', 'rh-colab__section');
    runtimesSection.append(el('h3', 'rh-colab__section-title', t('devicesPage.colab.runtimes')));
    if (runtimes.length || activeAllocs.length || waitingAllocs.length) {
      const list = el('div', 'rh-colab__runtime-list');
      const seen = new Set<string>();

      const runtimeCard = (label: string, metaLine: string, actions: HTMLElement[]) => {
        const card = el('div', 'rh-colab__runtime-card');
        const head = el('div', 'rh-colab__runtime-head');
        head.append(
          el('span', 'rh-colab__status-dot', ''),
          el('strong', 'rh-colab__runtime-title', label),
        );
        const meta = el('span', 'rh-colab__runtime-meta devices-muted', metaLine);
        const actionsRow = el('div', 'rh-colab__runtime-actions');
        actionsRow.append(...actions);
        card.append(head, meta, actionsRow);
        return card;
      };

      for (const alloc of activeAllocs) {
        if (seen.has(alloc.runtime.name)) continue;
        seen.add(alloc.runtime.name);
        const actions: HTMLElement[] = [];
        if (onUseInChat) {
          actions.push(createButton({
            label: t('devicesPage.resources.openInChat'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => { dialog.close(); onUseInChat(alloc.id); },
          }));
        }
        if (client.releaseColab) {
          actions.push(createButton({
            label: releasing === alloc.runtime.name ? t('devicesPage.colab.releasing') : t('devicesPage.colab.release'),
            variant: 'danger',
            size: 'sm',
            disabled: busy || releasing !== '',
            onClick: () => void releaseRuntime(alloc.runtime.name),
          }));
        }
        const shortName = alloc.runtime.name.replace(/^runtimes\//, '');
        const metaParts = [shortName, alloc.id];
        if (alloc.runtime.version) metaParts.push(alloc.runtime.version);
        list.append(runtimeCard(
          colabSpecLabel(alloc.runtime.runtimeSpec),
          metaParts.join(' · '),
          actions,
        ));
      }
      for (const rt of runtimes) {
        if (seen.has(rt.name)) continue;
        const actions: HTMLElement[] = [];
        if (client.releaseColab) {
          actions.push(createButton({
            label: releasing === rt.name ? t('devicesPage.colab.releasing') : t('devicesPage.colab.release'),
            variant: 'danger',
            size: 'sm',
            disabled: busy || releasing !== '',
            onClick: () => void releaseRuntime(rt.name),
          }));
        }
        const shortName = rt.name.replace(/^runtimes\//, '');
        const metaParts = [shortName];
        if (rt.version) metaParts.push(rt.version);
        list.append(runtimeCard(
          colabSpecLabel(rt.runtimeSpec),
          metaParts.join(' · '),
          actions,
        ));
      }
      for (const wait of waitingAllocs) {
        const actions: HTMLElement[] = [];
        if (client.cancelColabWait) {
          actions.push(createButton({
            label: cancelling === wait.id ? t('devicesPage.colab.cancellingWait') : t('devicesPage.colab.cancelWait'),
            variant: 'danger',
            size: 'sm',
            disabled: busy || cancelling !== '',
            onClick: () => void cancelWait(wait.id),
          }));
        }
        const card = runtimeCard(
          colabSpecLabel(wait.spec),
          `${t('devicesPage.colab.waitingTitle')} · ${wait.id}`,
          actions,
        );
        card.classList.add('rh-colab__runtime-card--waiting');
        list.append(card);
      }
      runtimesSection.append(list);
    } else {
      runtimesSection.append(el('p', 'devices-muted', t('devicesPage.colab.noRuntimes')));
    }
    body.append(runtimesSection);

    const specs = (inventory.runtime_specs ?? []).filter(spec => spec.eligible);
    if (specs.length) {
      const specsSection = el('section', 'rh-colab__section');
      specsSection.append(el('h3', 'rh-colab__section-title', t('devicesPage.colab.specs')));
      const pills = el('div', 'rh-colab__spec-pills');
      for (const { key } of specs) {
        const isSelected = selectedSpec
          && selectedSpec.variant === key.variant
          && selectedSpec.accelerator === key.accelerator
          && selectedSpec.shape === key.shape;
        const pill = document.createElement('button');
        pill.type = 'button';
        pill.className = isSelected ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
        pill.textContent = colabSpecLabel(key);
        pill.addEventListener('click', () => {
          selectedSpec = isSelected ? null : key;
          render();
        });
        pills.append(pill);
      }
      specsSection.append(pills);
      body.append(specsSection);
    }

    if (latestAllocation?.state === 'ready' && latestAllocation.runtime) {
      const okBox = createAlert({
        variant: 'info',
        title: `${t('devicesPage.colab.allocatedReady')}: ${colabSpecLabel(latestAllocation.runtime.runtimeSpec)} (${latestAllocation.allocation_id})`,
      }).el;
      body.append(okBox);
    }

    const actions = el('div', 'rh-colab__actions');
    if (client.allocateColab) {
      actions.append(createButton({
        label: busy ? t('devicesPage.colab.checking') : t('devicesPage.colab.launchDirect'),
        variant: 'primary',
        disabled: busy,
        onClick: () => void allocateDirect(),
      }));
    } else if (client.createResourceChange && review) {
      actions.append(createButton({
        label: t('devicesPage.colab.use'),
        variant: 'primary',
        disabled: busy,
        onClick: () => void requestComputeFallback(),
      }));
    }
    if (onUseInChat) {
      actions.append(createButton({
        label: t('devicesPage.resources.openInChat'),
        variant: 'secondary',
        disabled: busy,
        onClick: () => {
          dialog.close();
          onUseInChat(latestAllocation?.allocation_id ?? activeAllocs[0]?.id);
        },
      }));
    }
    actions.append(
      createButton({ label: t('devicesPage.colab.refresh'), variant: 'ghost', disabled: busy, onClick: () => void load() }),
      createButton({
        label: t('devicesPage.colab.editConfig'),
        variant: 'ghost',
        disabled: busy,
        onClick: () => { advanced = true; editingConfig = true; resetError(); render(); },
      }),
      createButton({ label: t('devicesPage.colab.disconnect'), variant: 'ghost', disabled: busy, onClick: () => void disconnect() }),
    );
    body.append(actions);
  }

  async function load(initial = false): Promise<void> {
    if (!initial) resetError();
    loading = true;
    render();
    try {
      if (!client.colabInventory) throw new Error(t('devicesPage.resources.unavailable'));
      inventory = await client.colabInventory(controller.signal);
      if (initial && bounced) {
        issue = inventory.oauth_error ?? { code: 'invalid_oauth_state' };
        advanced = inventory.mode === 'custom_byo';
      }
    } catch (failure) {
      issue = issueFrom(failure);
      if (client.colabStatus && !controller.signal.aborted) {
        const local = await client.colabStatus(controller.signal).catch(() => undefined);
        if (local) {
          const forceDisconnected = issue.code === 'INVALID_CLIENT_CONFIG'
            || issue.code === 'colab_connect_required'
            || issue.code === 'COLAB_API_DISABLED';
          inventory = {
            ...local,
            connected: forceDisconnected ? false : Boolean(local.connected),
          };
          if (issue.code === 'INVALID_CLIENT_CONFIG' && local.mode === 'custom_byo') {
            advanced = true;
            editingConfig = true;
          }
        } else if (issue.code === 'COLAB_API_DISABLED') {
          inventory = undefined;
        }
      } else {
        inventory = undefined;
      }
    } finally {
      loading = false;
      render();
    }
  }

  async function saveConfig(payload: ColabConfigPayload): Promise<void> {
    if (busy || !client.configureColab) return;
    resetError();
    busy = true;
    render();
    try {
      await client.configureColab(payload);
      editingConfig = false;
      draft = newDraft();
      toast(t('devicesPage.colab.configSaved'), { variant: 'success' });
      if (client.colabStatus) {
        inventory = { ...await client.colabStatus(controller.signal), connected: false };
      } else { await load(); }
    } catch (failure) {
      issue = issueFrom(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function authorize(mode: ColabMode): Promise<void> {
    if (busy || !client.authorizeColab) return;
    busy = true;
    resetError();
    // Reserve the tab during the trusted click, before awaiting network I/O.
    let popup: Window | null = null;
    try {
      if (client.colabStatus) popup = window.open('about:blank', '_blank');
      if (popup) popup.opener = null;
    } catch { popup?.close(); popup = null; }
    render();
    try {
      const start = mode === 'custom_byo' && includeDrive && !inventory?.gdrive_connected
        ? await client.authorizeColab(mode, !!popup, { include_drive: true, drive_access_scope: 'read_write' })
        : await client.authorizeColab(mode, !!popup);
      const url = new URL(start.authorization_url);
      if (url.origin !== 'https://accounts.google.com' || url.pathname !== '/o/oauth2/v2/auth') {
        throw { code: 'invalid_authorization_code' };
      }
      if (controller.signal.aborted) { popup?.close(); return; }
      if (!popup) { window.location.assign(url.href); return; }
      waiting = new AbortController();
      expectedUri = url.searchParams.get('redirect_uri') || inventory?.suggested_redirect_uri || defaultRedirectUri();
      popup.location.replace(url.href);
      render();
      const status = await waitForColab(client, start.flow_id, waiting.signal);
      waiting = undefined;
      if (controller.signal.aborted) return;
      if (status.oauth_error || !status.connected) {
        issue = status.oauth_error || { code: 'invalid_oauth_state' };
        inventory = { ...status, connected: false };
      } else {
        latestAllocation = null;
        selectedSpec = null;
        editingConfig = false;
        draft = newDraft();
        await load();
      }
    } catch (failure) {
      if (!waiting?.signal.aborted) issue = issueFrom(failure);
    } finally {
      popup?.close();
      waiting = undefined;
      busy = false;
      render();
    }
  }

  async function allocateDirect(): Promise<void> {
    if (busy || !client.allocateColab) return;
    busy = true;
    resetError();
    render();
    try {
      const res = await client.allocateColab(selectedSpec ?? undefined);
      latestAllocation = res;
      if (res.state === 'ready') {
        toast(t('devicesPage.colab.allocatedReady'), { variant: 'success' });
      } else if (res.state === 'creating') {
        toast(t('devicesPage.colab.pending'), { variant: 'info' });
      } else if (res.state === 'waiting') {
        toast(t('devicesPage.colab.waitingTitle'), { variant: 'info' });
      } else if (res.state === 'failed') {
        error = t('devicesPage.colab.failed');
      }
      await load();
    } catch (failure) {
      issue = issueFrom(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function requestComputeFallback(): Promise<void> {
    if (busy || !client.createResourceChange || !review) return;
    busy = true;
    resetError();
    render();
    try {
      const change = await client.createResourceChange({ operation: 'prepare_colab' });
      if (!controller.signal.aborted) review(change.id);
    } catch (failure) {
      issue = issueFrom(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function releaseRuntime(runtimeName: string): Promise<void> {
    if (busy || releasing || !client.releaseColab) return;
    if (!window.confirm(t('devicesPage.colab.releaseConfirm'))) return;
    busy = true;
    releasing = runtimeName;
    resetError();
    render();
    try {
      await client.releaseColab(runtimeName);
      if (inventory) {
        inventory = {
          ...inventory,
          runtimes: (inventory.runtimes ?? []).filter(rt => rt.name !== runtimeName),
          active_allocations: (inventory.active_allocations ?? []).filter(a => a.runtime.name !== runtimeName),
        };
        render();
      }
      toast(t('devicesPage.colab.released'), { variant: 'success' });
      await load();
    } catch (failure) {
      // Stay on the card: Google did not confirm the release, so the
      // runtime is still assigned and the card must not claim otherwise.
      error = t('devicesPage.colab.releaseFailed');
      void failure;
    } finally {
      busy = false;
      releasing = '';
      render();
    }
  }

  async function cancelWait(allocationId: string): Promise<void> {
    if (busy || cancelling || !client.cancelColabWait) return;
    busy = true;
    cancelling = allocationId;
    resetError();
    render();
    try {
      await client.cancelColabWait(allocationId);
      if (inventory) {
        inventory = {
          ...inventory,
          waiting_allocations: (inventory.waiting_allocations ?? []).filter(w => w.id !== allocationId),
        };
        render();
      }
      toast(t('devicesPage.colab.waitCancelled'), { variant: 'success' });
      await load();
    } catch (failure) {
      error = t('devicesPage.colab.failed');
      void failure;
    } finally {
      busy = false;
      cancelling = '';
      render();
    }
  }

  async function disconnect(): Promise<void> {
    if (busy || !client.disconnectColab) return;
    busy = true;
    resetError();
    render();
    try {
      await client.disconnectColab();
      latestAllocation = null;
      inventory = { ...inventory, connected: false, configured: inventory?.configured ?? true };
      advanced = false;
    } catch (failure) {
      issue = issueFrom(failure);
    } finally {
      busy = false;
      render();
    }
  }

  controller.signal.addEventListener('abort', () => waiting?.abort(), { once: true });
  void dialog.open().then(() => {
    if (controller.signal.aborted) return;
    controller.abort();
    closed();
  });
  void load(true);
  return () => {
    controller.abort();
    dialog.close();
  };
}
