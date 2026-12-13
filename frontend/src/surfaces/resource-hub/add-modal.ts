/** Unified Connect / Edit Resource Modal for the Resource Hub.
 *
 * Replaces kicking the user out to chat on "+ Add resource": lets owners
 * immediately pick a blueprint (Google Colab / Gemini, Google Drive, WebDAV,
 * S3 / OSS / R2, Rclone / NFS Mount, Cloud GPU, Pair Device, Network Endpoint,
 * or Ask Agent) and register/edit + probe custom resources inline.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, toast } from '../../ui';
import type {
  CustomResourceCreatePayload, CustomResourcePatchPayload, HubAccessMode, HubCategory,
  HubPresetBlueprint, HubResourceItem,
} from '../../features/devices/hub-model';
import { categoryLabel } from './view';

export interface ResourceModalPorts {
  presets: readonly HubPresetBlueprint[];
  editing?: HubResourceItem;
  onCreate(payload: CustomResourceCreatePayload, probeAfter: boolean): Promise<void>;
  onUpdate(customId: string, payload: CustomResourcePatchPayload, probeAfter: boolean): Promise<void>;
  onOpenColab?(): void;
  onOpenGdrive?(): void;
  onOpenRemoteAccess?(): void;
  onOpenPairWizard?(): void;
  onOpenNetworkSettings?(): void;
  onOpenSettingsTab?(tab: string): void;
  onAskAgent?(): void;
  onClose?(): void;
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K, className = '', text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

const FALLBACK_PRESETS: readonly HubPresetBlueprint[] = [
  {
    id: 'google_colab', category: 'compute', subtype: 'google_colab',
    name: 'Google Colab (Gemini)', provider: 'Google / Gemini', action_kind: 'open_colab',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    default_subscription: 'Gemini / Colab Pro',
  },
  {
    id: 'google_drive', category: 'storage', subtype: 'google_drive',
    name: 'Google Drive', provider: 'Google One / Drive API v3', action_kind: 'open_gdrive',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    default_subscription: 'Google One / Gemini',
  },
  {
    id: 'remote_access', category: 'network', subtype: 'remote_access',
    name: 'Public Link & Mobile QR', provider: 'Cloudflare Tunnel / Tailscale / FRP', action_kind: 'open_remote_access',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
  },
  {
    id: 'webdav', category: 'storage', subtype: 'webdav',
    name: 'WebDAV Cloud Drive', provider: 'WebDAV / AList / Nextcloud', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://dav.example.com/dav/workspace', mount_placeholder: '/mnt/webdav',
  },
  {
    id: 's3_oss', category: 'storage', subtype: 's3_oss',
    name: 'S3 / OSS / R2 Bucket', provider: 'S3 / Aliyun OSS / Cloudflare R2', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 's3://my-agent-bucket/datasets', mount_placeholder: '/mnt/s3-datasets',
  },
  {
    id: 'rclone_mount', category: 'storage', subtype: 'rclone',
    name: 'Rclone / NFS / SMB Drive', provider: 'Rclone / Network Mount', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: false,
    endpoint_placeholder: 'rclone://onedrive:projects', mount_placeholder: '/mnt/cloud-drive',
  },
  {
    id: 'cloud_compute', category: 'compute', subtype: 'cloud_compute',
    name: 'Cloud GPU / Notebook', provider: 'RunPod / Modal / Jupyter / Remote GPU', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://gpu-cluster.example.com',
  },
  {
    id: 'pair_node', category: 'nodes', subtype: 'paired_node',
    name: 'Pair Computer or Server', provider: 'Tofu Node', action_kind: 'open_wizard',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
  },
  {
    id: 'network_endpoint', category: 'network', subtype: 'network_endpoint',
    name: 'Network Route / Proxy / Service', provider: 'Custom Network', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://internal-api.example.com/health',
  },
];

export function openResourceConnectModal(ports: ResourceModalPorts): () => void {
  const presets = ports.presets.length ? ports.presets : FALLBACK_PRESETS;
  const editing = ports.editing;
  const customId = editing
    ? (typeof editing.meta?.custom_id === 'string'
      ? editing.meta.custom_id
      : editing.id.replace(/^custom:/, ''))
    : null;

  let selectedBlueprint: HubPresetBlueprint | null = editing
    ? {
      id: editing.subtype,
      category: editing.category,
      subtype: editing.subtype,
      name: editing.name,
      provider: editing.provider ?? '',
      action_kind: 'custom_form',
      supports_endpoint: true,
      supports_mount: editing.category === 'storage',
      supports_secret: true,
    }
    : null;
  let errorText = '';
  let submitting = false;

  const body = el('div', 'rh-modal');
  const dialog = createDialog({
    title: editing ? t('devicesPage.hub.editTitle') : t('devicesPage.hub.connectTitle'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-modal-shell');

  const renderBlueprints = () => {
    body.replaceChildren();
    body.append(el('p', 'rh-form__hint', t('devicesPage.hub.connectLead')));
    const grid = el('div', 'rh-blueprints');
    for (const bp of presets) {
      const btn = el('button', 'rh-blueprint');
      btn.type = 'button';
      btn.dataset.blueprintId = bp.id;
      const badge = el('span', 'ui-badge', categoryLabel(bp.category));
      const title = el('span', 'rh-blueprint__title', bp.name);
      const prov = el('span', 'rh-blueprint__provider', bp.provider);
      btn.append(badge, title, prov);
      btn.addEventListener('click', () => {
        if (bp.action_kind === 'open_colab') {
          dialog.close();
          ports.onOpenColab?.();
          return;
        }
        if (bp.action_kind === 'open_gdrive') {
          dialog.close();
          ports.onOpenGdrive?.();
          return;
        }
        if (bp.action_kind === 'open_remote_access') {
          dialog.close();
          ports.onOpenRemoteAccess?.();
          return;
        }
        if (bp.action_kind === 'open_wizard') {
          dialog.close();
          ports.onOpenPairWizard?.();
          return;
        }
        if (bp.action_kind === 'open_settings_subscriptions') {
          dialog.close();
          ports.onOpenSettingsTab?.('subscriptions');
          return;
        }
        if (bp.action_kind === 'open_settings_api') {
          dialog.close();
          ports.onOpenSettingsTab?.('api');
          return;
        }
        selectedBlueprint = bp;
        errorText = '';
        renderForm();
      });
      grid.append(btn);
    }
    body.append(grid);

    const extras = el('div', 'ui-row ui-row--wrap');
    if (ports.onOpenNetworkSettings) {
      extras.append(createButton({
        label: t('devicesPage.hub.openProxySettings'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onOpenNetworkSettings?.();
        },
      }));
    }
    if (ports.onAskAgent) {
      extras.append(createButton({
        label: t('devicesPage.hub.askAgentConnect'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onAskAgent?.();
        },
      }));
    }
    if (extras.childElementCount) body.append(extras);
  };

  const renderForm = () => {
    const bp = selectedBlueprint;
    if (!bp) { renderBlueprints(); return; }
    body.replaceChildren();
    let errorBanner: HTMLElement | null = null;
    const syncError = () => {
      errorBanner?.remove();
      errorBanner = null;
      if (!errorText) return;
      const alert = createAlert({ variant: 'error', title: errorText }).el;
      alert.classList.add('rh-modal-error');
      body.prepend(alert);
      errorBanner = alert;
    };
    syncError();
    const form = el('form', 'rh-form');
    const grid = el('div', 'rh-form__grid');

    const makeField = (
      labelText: string,
      control: HTMLElement,
      full = false,
      hint?: string,
    ) => {
      const wrap = el('label', full ? 'rh-form__field rh-form__field--full' : 'rh-form__field');
      wrap.append(el('span', 'rh-form__label', labelText), control);
      if (hint) wrap.append(el('span', 'rh-form__hint', hint));
      grid.append(wrap);
    };

    const nameInput = el('input', 'rh-form__input');
    nameInput.type = 'text';
    nameInput.required = true;
    nameInput.maxLength = 128;
    nameInput.value = editing ? editing.name : bp.name;
    makeField(t('devicesPage.hub.fieldName'), nameInput);

    const providerInput = el('input', 'rh-form__input');
    providerInput.type = 'text';
    providerInput.maxLength = 128;
    providerInput.value = editing ? (editing.provider ?? '') : bp.provider;
    makeField(t('devicesPage.hub.fieldProvider'), providerInput);

    const categorySelect = el('select', 'rh-form__select');
    const cats: HubCategory[] = ['storage', 'compute', 'network', 'nodes', 'subscriptions'];
    for (const cat of cats) {
      const opt = document.createElement('option');
      opt.value = cat;
      opt.textContent = categoryLabel(cat);
      opt.selected = (editing?.category ?? bp.category) === cat;
      categorySelect.append(opt);
    }
    makeField(t('devicesPage.hub.fieldCategory'), categorySelect);

    const accessSelect = el('select', 'rh-form__select');
    const modes: Array<{ value: '' | HubAccessMode; label: string }> = [
      { value: 'read_write', label: t('devicesPage.hub.modeRw') },
      { value: 'read_only', label: t('devicesPage.hub.modeRo') },
      { value: '', label: '—' },
    ];
    const initialMode = editing?.access_mode ?? (bp.category === 'storage' ? 'read_write' : '');
    for (const mode of modes) {
      const opt = document.createElement('option');
      opt.value = mode.value;
      opt.textContent = mode.label;
      opt.selected = initialMode === mode.value;
      accessSelect.append(opt);
    }
    makeField(t('devicesPage.hub.fieldAccessMode'), accessSelect);

    const endpointInput = el('input', 'rh-form__input');
    endpointInput.type = 'text';
    endpointInput.maxLength = 2048;
    endpointInput.placeholder = bp.endpoint_placeholder ?? 'https://... / s3://... / gdrive://... / rclone://...';
    endpointInput.value = editing?.endpoint ?? '';
    makeField(t('devicesPage.hub.fieldEndpoint'), endpointInput, true, t('devicesPage.hub.endpointHint'));

    const mountInput = el('input', 'rh-form__input');
    mountInput.type = 'text';
    mountInput.maxLength = 1024;
    mountInput.placeholder = bp.mount_placeholder ?? '/mnt/cloud-drive';
    mountInput.value = editing?.mount_path ?? '';
    if (bp.supports_mount || editing?.mount_path) {
      makeField(t('devicesPage.hub.fieldMountPath'), mountInput, false);
    }

    const subInput = el('input', 'rh-form__input');
    subInput.type = 'text';
    subInput.maxLength = 128;
    subInput.placeholder = 'Gemini AI Pro / Google One / AWS';
    subInput.value = editing?.linked_subscription ?? bp.default_subscription ?? '';
    makeField(t('devicesPage.hub.fieldSubscription'), subInput, !(bp.supports_mount || editing?.mount_path));

    const secretInput = el('input', 'rh-form__input');
    secretInput.type = 'password';
    secretInput.autocomplete = 'new-password';
    secretInput.placeholder = editing?.has_secret
      ? t('devicesPage.hub.secretKeepHint')
      : t('devicesPage.hub.secretPlaceholder');
    if (bp.supports_secret || editing?.has_secret) {
      makeField(t('devicesPage.hub.fieldSecret'), secretInput, true, t('devicesPage.hub.secretSealedNote'));
    }

    const notesInput = el('textarea', 'rh-form__textarea');
    notesInput.rows = 2;
    notesInput.maxLength = 1024;
    notesInput.value = editing?.notes ?? '';
    makeField(t('devicesPage.hub.fieldNotes'), notesInput, true);

    form.append(grid);

    const probeCheckWrap = el('label', 'rh-form__check');
    const probeCheck = document.createElement('input');
    probeCheck.type = 'checkbox';
    probeCheck.checked = true;
    probeCheckWrap.append(probeCheck, el('span', '', t('devicesPage.hub.probeOnSave')));
    form.append(probeCheckWrap);

    const actions = el('div', 'rh-form__actions');
    if (!editing) {
      actions.append(createButton({
        label: t('devicesPage.hub.backBlueprints'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          selectedBlueprint = null;
          errorText = '';
          renderBlueprints();
        },
      }));
    }
    const submitBtn = createButton({
      label: editing ? t('devicesPage.hub.saveChanges') : t('devicesPage.hub.registerSave'),
      variant: 'primary',
      size: 'sm',
      type: 'submit',
      disabled: submitting,
    });
    actions.append(submitBtn);
    form.append(actions);

    form.addEventListener('submit', async event => {
      event.preventDefault();
      if (submitting) return;
      submitting = true;
      errorText = '';
      syncError();
      submitBtn.disabled = true;
      const modeVal = accessSelect.value as '' | HubAccessMode;
      const base = {
        category: categorySelect.value as HubCategory,
        subtype: bp.subtype,
        name: nameInput.value.trim(),
        provider: providerInput.value.trim() || undefined,
        endpoint: endpointInput.value.trim() || undefined,
        mount_path: mountInput.isConnected ? (mountInput.value.trim() || undefined) : undefined,
        access_mode: modeVal || undefined,
        linked_subscription: subInput.value.trim() || undefined,
        notes: notesInput.value.trim() || undefined,
        secret: secretInput.isConnected && secretInput.value ? secretInput.value : undefined,
      };
      try {
        if (editing && customId) {
          await ports.onUpdate(customId, {
            ...base,
            expected_version: editing.version,
          }, probeCheck.checked);
          toast(t('devicesPage.hub.savedToast', { name: base.name }), { variant: 'success' });
        } else {
          await ports.onCreate(base, probeCheck.checked);
          toast(t('devicesPage.hub.createdToast', { name: base.name }), { variant: 'success' });
        }
        dialog.close();
      } catch (err) {
        errorText = err instanceof Error ? err.message : String(err);
        submitting = false;
        submitBtn.disabled = false;
        syncError();
      }
    });

    body.append(form);
    window.setTimeout(() => nameInput.focus(), 0);
  };

  if (editing) renderForm();
  else renderBlueprints();

  void dialog.open().then(() => { ports.onClose?.(); });
  return () => { dialog.close(); };
}
