/** Google Colab graphical OAuth setup, 1-click GPU allocation & live runtime console.
 *
 * Zero CLI or manual server file editing: owners can upload/paste a Google Cloud
 * Console OAuth JSON (or enter Client ID + Secret directly) in the UI, save it
 * atomically via PUT /api/v4/resources/colab/config, sign in via PKCE OAuth,
 * and launch/reuse GPU runtimes in 1 click via POST /api/v4/resources/colab/allocate.
 */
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

export interface ColabInventory {
  configured: boolean;
  connected: boolean;
  reconnect?: boolean;
  suggested_redirect_uri?: string;
  redirect_uri?: string;
  client_id_preview?: string;
  runtimes?: { name: string; runtimeSpec: ColabSpec; version: string }[];
  runtime_specs?: { key: ColabSpec; eligible: boolean }[];
  active_allocations?: ColabActiveAllocation[];
}

export interface ColabConfigPayload {
  google_json?: string;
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
  state: 'ready' | 'creating' | 'failed' | 'offered';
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
    : 'http://localhost:8000';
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
  let configMode: 'json' | 'manual' = 'json';
  let jsonInput = '';
  let clientIdInput = '';
  let clientSecretInput = '';
  let redirectUriInput = '';
  let selectedSpec: ColabSpec | null = null;
  let latestAllocation: ColabAllocationResult | null = null;
  let error = bounced ? t('devicesPage.colab.authorizationFailed') : '';

  function resolvedRedirectUri(): string {
    return redirectUriInput.trim()
      || inventory?.redirect_uri
      || inventory?.suggested_redirect_uri
      || defaultRedirectUri();
  }

  function renderConfigForm(): HTMLElement {
    const wrap = el('div', 'rh-colab__setup');
    const intro = el('p', 'rh-colab__lead', t('devicesPage.colab.guiIntro'));
    wrap.append(intro);

    // Step 1: 1-click copyable Redirect URI + Google Cloud Console link
    const step1 = el('div', 'rh-colab__step');
    const step1Head = el('div', 'rh-colab__step-head');
    step1Head.append(
      el('span', 'rh-colab__step-num', '1'),
      el('strong', '', t('devicesPage.colab.stepRedirect')),
    );
    const uri = resolvedRedirectUri();
    const uriBox = el('div', 'rh-colab__copy-row');
    const uriCode = el('code', 'rh-colab__uri', uri);
    const copyBtn = createButton({
      label: t('devicesPage.wizard.copy'),
      variant: 'secondary',
      size: 'sm',
      onClick: async () => {
        try {
          await navigator.clipboard.writeText(uri);
          copyBtn.textContent = t('devicesPage.wizard.copied');
          toast(t('devicesPage.wizard.copied'), { variant: 'success' });
        } catch {
          toast(uri, { variant: 'info' });
        }
      },
    });
    uriBox.append(uriCode, copyBtn);

    const consoleRow = el('div', 'rh-colab__hint-row');
    consoleRow.append(el('span', 'devices-muted', t('devicesPage.colab.consoleHint')));
    const consoleLink = document.createElement('a');
    consoleLink.href = 'https://console.cloud.google.com/apis/credentials';
    consoleLink.target = '_blank';
    consoleLink.rel = 'noopener noreferrer';
    consoleLink.className = 'rh-colab__ext-link';
    consoleLink.textContent = t('devicesPage.colab.openConsole');
    consoleRow.append(consoleLink);
    step1.append(step1Head, uriBox, consoleRow);
    wrap.append(step1);

    // Step 2: Import Google Cloud JSON or enter Client ID + Secret
    const step2 = el('div', 'rh-colab__step');
    const step2Head = el('div', 'rh-colab__step-head');
    step2Head.append(
      el('span', 'rh-colab__step-num', '2'),
      el('strong', '', t('devicesPage.colab.stepCredentials')),
    );
    const tabs = el('div', 'rh-colab__mode-tabs');
    const jsonTab = createButton({
      label: t('devicesPage.colab.modeJson'),
      variant: configMode === 'json' ? 'primary' : 'ghost',
      size: 'sm',
      onClick: () => { configMode = 'json'; render(); },
    });
    const manualTab = createButton({
      label: t('devicesPage.colab.modeManual'),
      variant: configMode === 'manual' ? 'primary' : 'ghost',
      size: 'sm',
      onClick: () => { configMode = 'manual'; render(); },
    });
    tabs.append(jsonTab, manualTab);
    step2.append(step2Head, tabs);

    if (configMode === 'json') {
      const uploadRow = el('div', 'rh-colab__upload-row');
      const fileInput = document.createElement('input');
      fileInput.type = 'file';
      fileInput.accept = '.json,application/json';
      fileInput.className = 'rh-colab__file-input';
      fileInput.addEventListener('change', async () => {
        const file = fileInput.files?.[0];
        if (!file) return;
        try {
          jsonInput = await file.text();
          error = '';
          render();
        } catch {
          error = t('devicesPage.colab.invalidJson');
          render();
        }
      });
      const pickBtn = createButton({
        label: t('devicesPage.colab.uploadJson'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => fileInput.click(),
      });
      uploadRow.append(fileInput, pickBtn, el('span', 'devices-muted', t('devicesPage.colab.jsonFileHint')));

      const textarea = document.createElement('textarea');
      textarea.className = 'rh-colab__textarea';
      textarea.rows = 5;
      textarea.placeholder = '{"web":{"client_id":"...apps.googleusercontent.com","client_secret":"GOCSPX-..."}}';
      textarea.value = jsonInput;
      textarea.addEventListener('input', () => { jsonInput = textarea.value; });
      step2.append(uploadRow, textarea);
    } else {
      const idLabel = el('label', 'rh-colab__field');
      idLabel.append(el('span', 'rh-colab__field-label', 'Client ID'));
      const idEl = document.createElement('input');
      idEl.type = 'text';
      idEl.className = 'rh-colab__input';
      idEl.placeholder = '1234567890-xxxx.apps.googleusercontent.com';
      idEl.value = clientIdInput;
      idEl.addEventListener('input', () => { clientIdInput = idEl.value; });
      idLabel.append(idEl);

      const secretLabel = el('label', 'rh-colab__field');
      secretLabel.append(el('span', 'rh-colab__field-label', 'Client Secret'));
      const secretEl = document.createElement('input');
      secretEl.type = 'password';
      secretEl.className = 'rh-colab__input';
      secretEl.placeholder = 'GOCSPX-...';
      secretEl.value = clientSecretInput;
      secretEl.addEventListener('input', () => { clientSecretInput = secretEl.value; });
      secretLabel.append(secretEl);

      const redirLabel = el('label', 'rh-colab__field');
      redirLabel.append(el('span', 'rh-colab__field-label', 'Redirect URI'));
      const redirEl = document.createElement('input');
      redirEl.type = 'url';
      redirEl.className = 'rh-colab__input';
      redirEl.value = redirectUriInput || uri;
      redirEl.addEventListener('input', () => { redirectUriInput = redirEl.value; });
      redirLabel.append(redirEl);

      step2.append(idLabel, secretLabel, redirLabel);
    }

    const actions = el('div', 'rh-colab__actions');
    actions.append(createButton({
      label: busy ? t('devicesPage.hub.probing') : t('devicesPage.colab.saveConfig'),
      variant: 'primary',
      disabled: busy || !client.configureColab,
      onClick: () => void saveConfig(),
    }));
    if (inventory?.configured) {
      actions.append(createButton({
        label: t('devicesPage.cancel'),
        variant: 'ghost',
        disabled: busy,
        onClick: () => { editingConfig = false; error = ''; render(); },
      }));
    }
    wrap.append(step2, actions);
    return wrap;
  }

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
    if (!inventory.configured || editingConfig) {
      body.append(renderConfigForm());
      return;
    }
    if (!inventory.connected) {
      const card = el('div', 'rh-colab__connect-card');
      card.append(
        el('p', 'rh-colab__lead', t('devicesPage.colab.readyToConnect')),
      );
      if (inventory.client_id_preview) {
        const meta = el('div', 'rh-colab__meta-line');
        meta.append(el('span', 'devices-muted', 'OAuth Client: '), el('code', '', inventory.client_id_preview));
        card.append(meta);
      }
      const actions = el('div', 'rh-colab__actions');
      actions.append(
        createButton({
          label: t(inventory.reconnect ? 'devicesPage.colab.reconnect' : 'devicesPage.colab.connect'),
          variant: 'primary',
          disabled: busy,
          onClick: () => void authorize(),
        }),
        createButton({
          label: t('devicesPage.colab.editConfig'),
          variant: 'ghost',
          disabled: busy,
          onClick: () => { editingConfig = true; error = ''; render(); },
        }),
      );
      card.append(actions);
      body.append(card);
      return;
    }

    // Connected view: zero-approval 1-click GPU launch + live runtimes + Agent readiness
    const banner = el('div', 'rh-colab__connected-banner');
    banner.append(
      el('span', 'rh-colab__dot'),
      el('div', 'rh-colab__connected-copy'),
    );
    banner.lastElementChild?.append(
      el('strong', '', t('devicesPage.colab.agentReadyTitle')),
      el('span', 'devices-muted', t('devicesPage.colab.agentReadyDesc')),
    );
    body.append(banner);

    const runtimes = inventory.runtimes ?? [];
    const activeAllocs = inventory.active_allocations ?? [];
    const runtimesSection = el('section', 'rh-colab__section');
    runtimesSection.append(el('h3', 'rh-colab__section-title', t('devicesPage.colab.runtimes')));
    if (runtimes.length || activeAllocs.length) {
      const list = el('div', 'rh-colab__runtime-list');
      const seen = new Set<string>();
      for (const alloc of activeAllocs) {
        seen.add(alloc.runtime.name);
        const row = el('div', 'rh-colab__runtime-row');
        const info = el('div', 'rh-colab__runtime-info');
        info.append(
          el('strong', '', colabSpecLabel(alloc.runtime.runtimeSpec)),
          el('span', 'devices-muted', `${alloc.runtime.name} · ${alloc.id}`),
        );
        row.append(info);
        if (onUseInChat) {
          row.append(createButton({
            label: t('devicesPage.resources.openInChat'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => { dialog.close(); onUseInChat(alloc.id); },
          }));
        }
        list.append(row);
      }
      for (const rt of runtimes) {
        if (seen.has(rt.name)) continue;
        const row = el('div', 'rh-colab__runtime-row');
        const info = el('div', 'rh-colab__runtime-info');
        info.append(
          el('strong', '', colabSpecLabel(rt.runtimeSpec)),
          el('span', 'devices-muted', rt.name),
        );
        row.append(info);
        list.append(row);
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
        onClick: () => { editingConfig = true; error = ''; render(); },
      }),
      createButton({ label: t('devicesPage.colab.disconnect'), variant: 'ghost', disabled: busy, onClick: () => void disconnect() }),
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

  async function saveConfig(): Promise<void> {
    if (busy || !client.configureColab) return;
    error = '';
    let payload: ColabConfigPayload;
    if (configMode === 'json') {
      const trimmed = jsonInput.trim();
      if (!trimmed) {
        error = t('devicesPage.colab.invalidJson');
        render();
        return;
      }
      payload = { google_json: trimmed, redirect_uri: resolvedRedirectUri() };
    } else {
      if (!clientIdInput.trim() || !clientSecretInput.trim()) {
        error = t('devicesPage.colab.missingFields');
        render();
        return;
      }
      payload = {
        client_id: clientIdInput.trim(),
        client_secret: clientSecretInput.trim(),
        redirect_uri: resolvedRedirectUri(),
      };
    }
    busy = true;
    render();
    try {
      await client.configureColab(payload);
      editingConfig = false;
      clientSecretInput = '';
      jsonInput = '';
      toast(t('devicesPage.colab.configSaved'), { variant: 'success' });
      await load();
    } catch (failure) {
      error = message(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function authorize(): Promise<void> {
    if (busy || !client.authorizeColab) return;
    busy = true;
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
      busy = false;
      render();
    }
  }

  async function allocateDirect(): Promise<void> {
    if (busy || !client.allocateColab) return;
    busy = true;
    error = '';
    render();
    try {
      const res = await client.allocateColab(selectedSpec ?? undefined);
      latestAllocation = res;
      if (res.state === 'ready') {
        toast(t('devicesPage.colab.allocatedReady'), { variant: 'success' });
      } else if (res.state === 'creating') {
        toast(t('devicesPage.colab.pending'), { variant: 'info' });
      } else if (res.state === 'failed') {
        error = t('devicesPage.colab.failed');
      }
      await load();
    } catch (failure) {
      error = message(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function requestComputeFallback(): Promise<void> {
    if (busy || !client.createResourceChange || !review) return;
    busy = true;
    error = '';
    render();
    try {
      const change = await client.createResourceChange({ operation: 'prepare_colab' });
      if (!controller.signal.aborted) review(change.id);
    } catch (failure) {
      error = message(failure);
    } finally {
      busy = false;
      render();
    }
  }

  async function disconnect(): Promise<void> {
    if (busy || !client.disconnectColab) return;
    busy = true;
    error = '';
    render();
    try {
      await client.disconnectColab();
      latestAllocation = null;
      inventory = {
        configured: true,
        connected: false,
        client_id_preview: inventory?.client_id_preview,
        redirect_uri: inventory?.redirect_uri,
        suggested_redirect_uri: inventory?.suggested_redirect_uri,
      };
    } catch (failure) {
      error = message(failure);
    } finally {
      busy = false;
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
