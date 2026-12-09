/** Graphical Zero-CLI Google Drive OAuth2 Setup & Live Cloud File Browser.
 *
 * Mirrors `colab.ts`: supports 1-click reuse of existing Google Colab OAuth
 * credentials, Google Cloud Console JSON upload/paste, manual Client ID/Secret,
 * PKCE OAuth authorization (read/write or read-only), live storage quota bar,
 * folder browsing, search, and text/Google Docs export preview—all without
 * requiring `rclone` or FUSE on the host.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, createSpinner, toast } from '../../ui';
import type { DevicesClient } from './client';
import { el } from './dom';

export interface GdriveStatus {
  configured: boolean;
  connected: boolean;
  reconnect?: boolean;
  colab_config_available?: boolean;
  suggested_redirect_uri?: string;
  redirect_uri?: string;
  client_id_preview?: string;
  access_scope?: 'read_write' | 'read_only';
  account_email?: string | null;
  display_name?: string | null;
  storage_usage_bytes?: number | null;
  storage_limit_bytes?: number | null;
}

export interface GdriveConfigPayload {
  reuse_colab?: boolean;
  google_json?: string;
  client_id?: string;
  client_secret?: string;
  redirect_uri?: string;
}

export interface GdriveConfigResult {
  configured: boolean;
  redirect_uri: string;
  client_id_preview: string;
}

export interface GdriveEntry {
  id: string;
  name: string;
  mime_type: string;
  is_folder: boolean;
  size_bytes?: number;
  modified_time?: string;
  web_view_link?: string;
}

export interface GdriveFileListResult {
  folder_id: string;
  query: string;
  files: GdriveEntry[];
}

export interface GdriveFileReadResult {
  file: GdriveEntry;
  exported_mime?: string | null;
  binary: boolean;
  size_bytes: number;
  truncated?: boolean;
  content?: string;
}

function defaultRedirectUri(): string {
  const origin = window.location.origin;
  const base = /^https?:\/\//.test(origin)
    ? origin + window.location.pathname.replace(/\/(?:index\.html)?$/, '')
    : 'http://localhost:15000';
  return `${base}/api/v4/resources/gdrive/oauth/callback`;
}

function formatBytes(bytes: number): string {
  const gib = 1024 ** 3;
  const mib = 1024 ** 2;
  if (bytes >= 1024 * gib) return `${(bytes / (1024 * gib)).toFixed(2)} TiB`;
  if (bytes >= gib) return `${(bytes / gib).toFixed(1)} GiB`;
  if (bytes >= mib) return `${(bytes / mib).toFixed(1)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

export function openGdrive(
  client: DevicesClient,
  bounced: boolean,
  closed: () => void,
  onUseInChat?: () => void,
): () => void {
  const body = el('div', 'rh-colab');
  const dialog = createDialog({
    title: 'Google Drive',
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-colab-dialog');
  const controller = new AbortController();

  let status: GdriveStatus | undefined;
  let loading = false;
  let busy = false;
  let editingConfig = false;
  let configMode: 'json' | 'manual' = 'json';
  let accessScope: 'read_write' | 'read_only' = 'read_write';
  let jsonInput = '';
  let clientIdInput = '';
  let clientSecretInput = '';
  let redirectUriInput = '';
  let error = bounced ? t('devicesPage.gdrive.authorizationFailed') : '';

  // Live file browser state
  let folderStack: Array<{ id: string; name: string }> = [{ id: 'root', name: t('devicesPage.gdrive.myDrive') }];
  let searchQuery = '';
  let files: GdriveEntry[] = [];
  let filesLoading = false;
  let preview: GdriveFileReadResult | null = null;

  function resolvedRedirectUri(): string {
    return redirectUriInput.trim()
      || status?.redirect_uri
      || status?.suggested_redirect_uri
      || defaultRedirectUri();
  }

  async function loadFiles(): Promise<void> {
    if (!client.gdriveFiles || !status?.connected) return;
    filesLoading = true;
    render();
    try {
      const current = folderStack[folderStack.length - 1];
      const res = await client.gdriveFiles(
        searchQuery.trim()
          ? { q: searchQuery.trim(), page_size: 40 }
          : { folder_id: current?.id || 'root', page_size: 40 },
        controller.signal,
      );
      if (controller.signal.aborted) return;
      files = res.files ?? [];
    } catch (err) {
      if (controller.signal.aborted) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      filesLoading = false;
      if (!controller.signal.aborted) render();
    }
  }

  async function load(): Promise<void> {
    if (!client.gdriveStatus) {
      error = t('devicesPage.resources.unavailable');
      render();
      return;
    }
    loading = true;
    render();
    try {
      status = await client.gdriveStatus(controller.signal);
      if (controller.signal.aborted) return;
      if (status.access_scope) accessScope = status.access_scope;
      error = bounced && !status.connected ? t('devicesPage.gdrive.authorizationFailed') : '';
      if (status.connected) {
        void loadFiles();
      }
    } catch (err) {
      if (controller.signal.aborted) return;
      error = err instanceof Error ? err.message : String(err);
    } finally {
      loading = false;
      if (!controller.signal.aborted) render();
    }
  }

  function renderConfigForm(): HTMLElement {
    const wrap = el('div', 'rh-colab__setup');
    wrap.append(el('p', 'rh-colab__lead', t('devicesPage.gdrive.guiIntro')));

    if (status?.colab_config_available && client.configureGdrive) {
      const reuseCard = el('div', 'rh-colab__connect-card');
      reuseCard.append(
        el('strong', '', t('devicesPage.gdrive.reuseColabTitle')),
        el('p', 'rh-colab__lead', t('devicesPage.gdrive.reuseColabDesc')),
      );
      const reuseBtn = createButton({
        label: t('devicesPage.gdrive.reuseColabBtn'),
        variant: 'primary',
        size: 'sm',
        disabled: busy,
        onClick: async () => {
          busy = true;
          error = '';
          render();
          try {
            await client.configureGdrive!({
              reuse_colab: true,
              redirect_uri: resolvedRedirectUri(),
            });
            editingConfig = false;
            toast(t('devicesPage.gdrive.configSaved'), { variant: 'success' });
            await load();
          } catch (err) {
            error = err instanceof Error ? err.message : String(err);
          } finally {
            busy = false;
            if (!controller.signal.aborted) render();
          }
        },
      });
      reuseCard.append(reuseBtn);
      wrap.append(reuseCard);
    }

    // Step 1: Copyable Redirect URI
    const step1 = el('div', 'rh-colab__step');
    const step1Head = el('div', 'rh-colab__step-head');
    step1Head.append(
      el('span', 'rh-colab__step-num', '1'),
      el('strong', '', t('devicesPage.gdrive.stepRedirect')),
    );
    const uri = resolvedRedirectUri();
    const uriBox = el('div', 'rh-colab__copy-row');
    uriBox.append(el('code', 'rh-colab__uri', uri));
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
    uriBox.append(copyBtn);
    const consoleRow = el('div', 'rh-colab__hint-row');
    consoleRow.append(el('span', 'devices-muted', t('devicesPage.gdrive.consoleHint')));
    const consoleLink = document.createElement('a');
    consoleLink.href = 'https://console.cloud.google.com/apis/credentials';
    consoleLink.target = '_blank';
    consoleLink.rel = 'noopener noreferrer';
    consoleLink.className = 'rh-colab__ext-link';
    consoleLink.textContent = t('devicesPage.colab.openConsole');
    consoleRow.append(consoleLink);
    step1.append(step1Head, uriBox, consoleRow);
    wrap.append(step1);

    // Step 2: Import JSON or Manual
    const step2 = el('div', 'rh-colab__step');
    const step2Head = el('div', 'rh-colab__step-head');
    step2Head.append(
      el('span', 'rh-colab__step-num', '2'),
      el('strong', '', t('devicesPage.colab.stepCredentials')),
    );
    const tabs = el('div', 'rh-colab__mode-tabs');
    tabs.append(
      createButton({
        label: t('devicesPage.colab.modeJson'),
        variant: configMode === 'json' ? 'primary' : 'ghost',
        size: 'sm',
        onClick: () => { configMode = 'json'; render(); },
      }),
      createButton({
        label: t('devicesPage.colab.modeManual'),
        variant: configMode === 'manual' ? 'primary' : 'ghost',
        size: 'sm',
        onClick: () => { configMode = 'manual'; render(); },
      }),
    );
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
        jsonInput = await file.text();
        render();
      });
      uploadRow.append(
        createButton({
          label: t('devicesPage.colab.uploadJson'),
          variant: 'secondary',
          size: 'sm',
          onClick: () => fileInput.click(),
        }),
        el('span', 'devices-muted', t('devicesPage.colab.jsonFileHint')),
        fileInput,
      );
      const area = document.createElement('textarea');
      area.className = 'rh-colab__textarea';
      area.rows = 4;
      area.placeholder = '{"web":{"client_id":"...","client_secret":"...","redirect_uris":[...]}}';
      area.value = jsonInput;
      area.addEventListener('input', () => { jsonInput = area.value; });
      step2.append(uploadRow, area);
    } else {
      const idField = el('label', 'rh-colab__field');
      idField.append(el('span', 'rh-colab__field-label', 'Client ID'));
      const idIn = document.createElement('input');
      idIn.className = 'rh-colab__input';
      idIn.type = 'text';
      idIn.placeholder = '1234567890-xxxx.apps.googleusercontent.com';
      idIn.value = clientIdInput;
      idIn.addEventListener('input', () => { clientIdInput = idIn.value; });
      idField.append(idIn);

      const secField = el('label', 'rh-colab__field');
      secField.append(el('span', 'rh-colab__field-label', 'Client Secret'));
      const secIn = document.createElement('input');
      secIn.className = 'rh-colab__input';
      secIn.type = 'password';
      secIn.placeholder = 'GOCSPX-…';
      secIn.value = clientSecretInput;
      secIn.addEventListener('input', () => { clientSecretInput = secIn.value; });
      secField.append(secIn);

      const uriField = el('label', 'rh-colab__field');
      uriField.append(el('span', 'rh-colab__field-label', 'Redirect URI'));
      const uriIn = document.createElement('input');
      uriIn.className = 'rh-colab__input';
      uriIn.type = 'url';
      uriIn.value = resolvedRedirectUri();
      uriIn.addEventListener('input', () => { redirectUriInput = uriIn.value; });
      uriField.append(uriIn);

      step2.append(idField, secField, uriField);
    }

    const actions = el('div', 'rh-colab__actions');
    actions.append(createButton({
      label: t('devicesPage.colab.saveConfig'),
      variant: 'primary',
      size: 'sm',
      disabled: busy,
      onClick: async () => {
        if (!client.configureGdrive) return;
        let payload: GdriveConfigPayload;
        if (configMode === 'json') {
          if (!jsonInput.trim()) {
            error = t('devicesPage.colab.invalidJson');
            render();
            return;
          }
          payload = { google_json: jsonInput.trim(), redirect_uri: resolvedRedirectUri() };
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
        error = '';
        render();
        try {
          await client.configureGdrive(payload);
          editingConfig = false;
          toast(t('devicesPage.gdrive.configSaved'), { variant: 'success' });
          await load();
        } catch (err) {
          error = err instanceof Error ? err.message : String(err);
        } finally {
          busy = false;
          if (!controller.signal.aborted) render();
        }
      },
    }));
    if (status?.configured) {
      actions.append(createButton({
        label: t('common.cancel'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => { editingConfig = false; render(); },
      }));
    }
    step2.append(actions);
    wrap.append(step2);
    return wrap;
  }

  function renderConnected(info: GdriveStatus): HTMLElement {
    const wrap = el('div', 'rh-colab__setup');

    const banner = el('div', 'rh-colab__connected-banner');
    const dot = el('span', 'rh-colab__dot');
    const copy = el('div', 'rh-colab__connected-copy');
    const title = info.account_email
      ? `${t('devicesPage.gdrive.connectedTitle')} · ${info.account_email}`
      : t('devicesPage.gdrive.connectedTitle');
    copy.append(
      el('strong', '', title),
      el('span', 'devices-muted', t('devicesPage.gdrive.agentReadyDesc')),
    );
    banner.append(dot, copy);
    wrap.append(banner);

    // Real storage quota meter
    if (typeof info.storage_usage_bytes === 'number' && typeof info.storage_limit_bytes === 'number' && info.storage_limit_bytes > 0) {
      const ratio = Math.min(1, Math.max(0, info.storage_usage_bytes / info.storage_limit_bytes));
      const pct = Math.round(ratio * 100);
      const meterBlock = el('div', 'rh-meter-block');
      const head = el('div', 'rh-meter-block__head');
      head.append(
        el('span', '', t('devicesPage.gdrive.storageQuota')),
        el('strong', '', `${formatBytes(info.storage_usage_bytes)} / ${formatBytes(info.storage_limit_bytes)} (${pct}%)`),
      );
      const bar = el('div', 'rh-meter');
      const fill = el('div', pct >= 85 ? 'rh-meter__fill rh-meter__fill--warn' : 'rh-meter__fill');
      fill.style.width = `${pct}%`;
      bar.append(fill);
      meterBlock.append(head, bar);
      wrap.append(meterBlock);
    }

    // Live file browser + search
    const browserSection = el('div', 'rh-colab__section');
    browserSection.append(el('h3', 'rh-colab__section-title', t('devicesPage.gdrive.filesTitle')));

    const barRow = el('div', 'rh-gdrive__toolbar');
    const searchInput = document.createElement('input');
    searchInput.type = 'search';
    searchInput.className = 'rh-colab__input rh-gdrive__search';
    searchInput.placeholder = t('devicesPage.gdrive.searchPlaceholder');
    searchInput.value = searchQuery;
    searchInput.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        e.preventDefault();
        searchQuery = searchInput.value;
        void loadFiles();
      }
    });
    searchInput.addEventListener('input', () => { searchQuery = searchInput.value; });
    const searchBtn = createButton({
      label: t('devicesPage.gdrive.searchBtn'),
      variant: 'secondary',
      size: 'sm',
      disabled: filesLoading,
      onClick: () => { void loadFiles(); },
    });
    barRow.append(searchInput, searchBtn);
    browserSection.append(barRow);

    if (folderStack.length > 1 && !searchQuery.trim()) {
      const crumbs = el('div', 'rh-gdrive__crumbs');
      folderStack.forEach((crumb, idx) => {
        const btn = createButton({
          label: idx === 0 ? crumb.name : `› ${crumb.name}`,
          variant: 'ghost',
          size: 'sm',
          onClick: () => {
            folderStack = folderStack.slice(0, idx + 1);
            preview = null;
            void loadFiles();
          },
        });
        crumbs.append(btn);
      });
      browserSection.append(crumbs);
    }

    if (filesLoading) {
      const spin = el('div', 'devices-loading ui-row');
      spin.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }), el('span', '', t('devicesPage.loading')));
      browserSection.append(spin);
    } else if (!files.length) {
      browserSection.append(el('p', 'devices-muted', t('devicesPage.gdrive.noFiles')));
    } else {
      const list = el('div', 'rh-gdrive__list');
      for (const entry of files) {
        const row = el('div', 'rh-gdrive__row');
        const infoBox = el('div', 'rh-gdrive__info');
        infoBox.append(
          el('strong', 'rh-gdrive__name', `${entry.is_folder ? '📁' : '📄'} ${entry.name}`),
          el('span', 'devices-muted', entry.is_folder
            ? t('devicesPage.gdrive.folderLabel')
            : [entry.size_bytes ? formatBytes(entry.size_bytes) : '', entry.mime_type].filter(Boolean).join(' · ')),
        );
        const rowBtns = el('div', 'rh-colab__actions');
        if (entry.is_folder) {
          rowBtns.append(createButton({
            label: t('devicesPage.gdrive.openFolder'),
            variant: 'secondary',
            size: 'sm',
            onClick: () => {
              searchQuery = '';
              folderStack.push({ id: entry.id, name: entry.name });
              preview = null;
              void loadFiles();
            },
          }));
        } else if (client.gdriveReadFile) {
          rowBtns.append(createButton({
            label: t('devicesPage.gdrive.previewFile'),
            variant: 'ghost',
            size: 'sm',
            disabled: busy,
            onClick: async () => {
              busy = true;
              error = '';
              render();
              try {
                preview = await client.gdriveReadFile!(entry.id, 32768);
              } catch (err) {
                error = err instanceof Error ? err.message : String(err);
              } finally {
                busy = false;
                if (!controller.signal.aborted) render();
              }
            },
          }));
        }
        row.append(infoBox, rowBtns);
        list.append(row);
      }
      browserSection.append(list);
    }

    if (preview) {
      const preCard = el('div', 'rh-gdrive__preview');
      const preHead = el('div', 'rh-gdrive__preview-head');
      preHead.append(
        el('strong', '', preview.file.name),
        createButton({
          label: t('common.close'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { preview = null; render(); },
        }),
      );
      preCard.append(preHead);
      if (preview.binary) {
        preCard.append(el('p', 'devices-muted', `${t('devicesPage.gdrive.binaryPreview')} (${formatBytes(preview.size_bytes)})`));
      } else {
        const pre = document.createElement('pre');
        pre.className = 'rh-gdrive__preview-code';
        pre.textContent = preview.content || '';
        preCard.append(pre);
      }
      browserSection.append(preCard);
    }

    wrap.append(browserSection);

    const footerActions = el('div', 'rh-colab__actions');
    if (onUseInChat) {
      footerActions.append(createButton({
        label: t('devicesPage.resources.openInChat'),
        variant: 'primary',
        size: 'sm',
        onClick: () => {
          dialog.close();
          onUseInChat();
        },
      }));
    }
    footerActions.append(
      createButton({
        label: t('devicesPage.colab.refresh'),
        variant: 'secondary',
        size: 'sm',
        disabled: busy,
        onClick: () => { void load(); },
      }),
      createButton({
        label: t('devicesPage.colab.editConfig'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => { editingConfig = true; render(); },
      }),
      createButton({
        label: t('devicesPage.colab.disconnect'),
        variant: 'danger',
        size: 'sm',
        disabled: busy,
        onClick: async () => {
          if (!client.disconnectGdrive) return;
          busy = true;
          error = '';
          render();
          try {
            await client.disconnectGdrive();
            files = [];
            preview = null;
            await load();
          } catch (err) {
            error = err instanceof Error ? err.message : String(err);
          } finally {
            busy = false;
            if (!controller.signal.aborted) render();
          }
        },
      }),
    );
    wrap.append(footerActions);
    return wrap;
  }

  function render(): void {
    body.replaceChildren();
    if (error) {
      body.append(createAlert({ variant: 'error', title: error }).el);
    }
    if (loading && !status) {
      const spin = el('div', 'devices-loading ui-row');
      spin.append(createSpinner({ size: 'sm', label: t('devicesPage.loading') }), el('span', '', t('devicesPage.loading')));
      body.append(spin);
      return;
    }
    if (!status || !status.configured || editingConfig) {
      body.append(renderConfigForm());
      return;
    }
    if (!status.connected) {
      const card = el('div', 'rh-colab__connect-card');
      card.append(
        el('p', 'rh-colab__lead', t('devicesPage.gdrive.readyToConnect')),
      );
      if (status.client_id_preview) {
        const meta = el('div', 'rh-colab__meta-line devices-muted');
        meta.append(el('span', '', 'Client ID:'), el('code', '', status.client_id_preview));
        card.append(meta);
      }
      const scopeRow = el('div', 'rh-colab__spec-pills');
      for (const mode of ['read_write', 'read_only'] as const) {
        const pill = document.createElement('button');
        pill.type = 'button';
        pill.className = accessScope === mode ? 'rh-colab__spec-pill rh-colab__spec-pill--active' : 'rh-colab__spec-pill';
        pill.textContent = mode === 'read_write' ? t('devicesPage.hub.modeRw') : t('devicesPage.hub.modeRo');
        pill.addEventListener('click', () => { accessScope = mode; render(); });
        scopeRow.append(pill);
      }
      card.append(scopeRow);
      const acts = el('div', 'rh-colab__actions');
      acts.append(
        createButton({
          label: status.reconnect ? t('devicesPage.colab.reconnect') : t('devicesPage.gdrive.connectBtn'),
          variant: 'primary',
          size: 'sm',
          disabled: busy,
          onClick: async () => {
            if (!client.authorizeGdrive) return;
            busy = true;
            error = '';
            render();
            try {
              const { authorization_url } = await client.authorizeGdrive(accessScope);
              window.location.assign(authorization_url);
            } catch (err) {
              error = err instanceof Error ? err.message : String(err);
              busy = false;
              if (!controller.signal.aborted) render();
            }
          },
        }),
        createButton({
          label: t('devicesPage.colab.editConfig'),
          variant: 'ghost',
          size: 'sm',
          onClick: () => { editingConfig = true; render(); },
        }),
      );
      card.append(acts);
      body.append(card);
      return;
    }
    body.append(renderConnected(status));
  }

  void load();
  void dialog.open().then(() => {
    controller.abort();
    closed();
  });
  return () => {
    controller.abort();
    dialog.close();
  };
}
