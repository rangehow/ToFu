/** Unified Resource Center Shared Credentials Manager Modal.
 *
 * Centralizes credential visibility, creation, one-place secret rotation, and
 * safe deletion across ALL Resource Center resources (Google OAuth for Colab &
 * Drive, S3/OSS/COS/R2, WebDAV/NAS/Nutstore, AList, Baidu/Quark/Aliyun/123Pan,
 * OneDrive, Dropbox, Git forges, Feishu/Yuque/Notion, ModelScope/HF, Databases,
 * GPU clouds, and Search APIs). Plaintext secrets are never echoed back.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, toast } from '../../ui';
import type {
  ResourceCredentialCreatePayload,
  ResourceCredentialPatchPayload,
  ResourceCredentialSummary,
} from '../../features/devices/hub-model';

export interface CredentialsModalPorts {
  credentials: readonly ResourceCredentialSummary[];
  canManage: boolean;
  onCreate?(payload: ResourceCredentialCreatePayload): Promise<ResourceCredentialSummary>;
  onUpdate?(id: string, payload: ResourceCredentialPatchPayload): Promise<ResourceCredentialSummary>;
  onDelete?(id: string, force?: boolean): Promise<void>;
  onOpenColab?(): void;
  onOpenGdrive?(): void;
  onChanged?(): Promise<void>;
  onClose?(): void;
}

const FAMILY_OPTIONS: ReadonlyArray<{ id: string; label: string }> = [
  { id: 's3_oss', label: 'S3 / OSS / COS / R2 / MinIO' },
  { id: 'webdav', label: 'WebDAV / NAS / Nutstore' },
  { id: 'alist', label: 'AList / OpenList' },
  { id: 'baidu_pan', label: 'Baidu Netdisk (百度网盘)' },
  { id: 'quark_pan', label: 'Quark Drive (夸克网盘)' },
  { id: 'aliyun_drive', label: 'Aliyun Drive (阿里云盘)' },
  { id: 'pan123', label: '123Pan (123云盘)' },
  { id: 'onedrive', label: 'OneDrive / SharePoint' },
  { id: 'dropbox', label: 'Dropbox' },
  { id: 'cloud_compute', label: 'Cloud GPU / Compute' },
  { id: 'local_llm', label: 'Local LLM (Ollama / vLLM)' },
  { id: 'git_forge', label: 'GitHub / Gitee / GitLab' },
  { id: 'feishu_yuque', label: 'Feishu / Yuque (飞书/语雀)' },
  { id: 'notion', label: 'Notion' },
  { id: 'model_hub', label: 'ModelScope / HuggingFace' },
  { id: 'database', label: 'Database / Vector Store' },
  { id: 'search_api', label: 'Search API' },
  { id: 'network_endpoint', label: 'Network / Gateway' },
  { id: 'generic', label: 'Generic / Custom' },
];

export function familyLabel(family: string): string {
  if (family === 'google') return 'Google OAuth (Colab & Drive)';
  return FAMILY_OPTIONS.find(f => f.id === family)?.label ?? family;
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K, className = '', text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

export function openResourceCredentialsModal(ports: CredentialsModalPorts): () => void {
  let list: ResourceCredentialSummary[] = [...ports.credentials];
  let editingId: string | null = null;
  let creating = false;
  let busy = false;
  let errorText = '';

  const body = el('div', 'rh-modal rh-cred-modal');
  const dialog = createDialog({
    title: t('devicesPage.hub.credentials.title'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-modal-shell');

  const render = () => {
    body.replaceChildren();
    body.append(el('p', 'rh-form__hint', t('devicesPage.hub.credentials.lead')));

    if (errorText) {
      body.append(createAlert({ variant: 'error', title: errorText }).el);
    }

    if (ports.canManage && ports.onCreate && !creating && !editingId) {
      const topBar = el('div', 'rh-cred-topbar');
      topBar.append(createButton({
        label: `+ ${t('devicesPage.hub.credentials.newBtn')}`,
        variant: 'primary',
        size: 'sm',
        disabled: busy,
        onClick: () => {
          creating = true;
          errorText = '';
          render();
        },
      }));
      body.append(topBar);
    }

    if (creating && ports.onCreate) {
      const form = el('form', 'rh-form rh-cred-form');
      const grid = el('div', 'rh-form__grid');

      const nameIn = el('input', 'rh-form__input');
      nameIn.type = 'text';
      nameIn.required = true;
      nameIn.maxLength = 128;
      nameIn.placeholder = t('devicesPage.hub.credentials.namePlaceholder');

      const familySel = el('select', 'rh-form__select');
      for (const opt of FAMILY_OPTIONS) {
        const o = document.createElement('option');
        o.value = opt.id;
        o.textContent = opt.label;
        familySel.append(o);
      }

      const secretIn = el('input', 'rh-form__input');
      secretIn.type = 'password';
      secretIn.required = true;
      secretIn.autocomplete = 'new-password';
      secretIn.placeholder = t('devicesPage.hub.secretPlaceholder');

      const notesIn = el('input', 'rh-form__input');
      notesIn.type = 'text';
      notesIn.maxLength = 256;
      notesIn.placeholder = t('devicesPage.hub.fieldNotes');

      const field = (label: string, ctrl: HTMLElement, full = false) => {
        const wrap = el('label', full ? 'rh-form__field rh-form__field--full' : 'rh-form__field');
        wrap.append(el('span', 'rh-form__label', label), ctrl);
        grid.append(wrap);
      };
      field(t('devicesPage.hub.credentials.fieldName'), nameIn);
      field(t('devicesPage.hub.credentials.fieldFamily'), familySel);
      field(t('devicesPage.hub.fieldSecret'), secretIn, true);
      field(t('devicesPage.hub.fieldNotes'), notesIn, true);
      form.append(grid);

      const acts = el('div', 'rh-form__actions');
      acts.append(
        createButton({
          label: t('common.cancel'),
          variant: 'ghost',
          size: 'sm',
          disabled: busy,
          onClick: () => { creating = false; errorText = ''; render(); },
        }),
        createButton({
          label: t('devicesPage.hub.credentials.saveBtn'),
          variant: 'primary',
          size: 'sm',
          type: 'submit',
          disabled: busy,
        }),
      );
      form.append(acts);
      form.addEventListener('submit', async e => {
        e.preventDefault();
        if (busy || !ports.onCreate) return;
        const name = nameIn.value.trim();
        const secret = secretIn.value;
        if (!name || !secret) return;
        busy = true;
        errorText = '';
        render();
        try {
          const created = await ports.onCreate({
            name,
            provider_family: familySel.value,
            secret,
            notes: notesIn.value.trim() || undefined,
          });
          list = [...list, created];
          creating = false;
          toast(t('devicesPage.hub.credentials.createdToast', { name }), { variant: 'success' });
          await ports.onChanged?.();
        } catch (err) {
          errorText = err instanceof Error ? err.message : String(err);
        } finally {
          busy = false;
          render();
        }
      });
      body.append(form);
    }

    if (!list.length) {
      body.append(el('p', 'devices-muted', t('devicesPage.hub.credentials.empty')));
      return;
    }

    const cards = el('div', 'rh-cred-list');
    for (const cred of list) {
      const card = el('article', 'rh-cred-card');
      card.dataset.credentialId = cred.id;

      const head = el('div', 'rh-cred-card__head');
      const titleGroup = el('div', 'rh-cred-card__titles');
      titleGroup.append(
        el('strong', 'rh-cred-card__name', cred.name),
        el('span', 'ui-badge', familyLabel(cred.provider_family)),
      );
      head.append(titleGroup);
      if (cred.account_hint) {
        head.append(el('code', 'rh-cred-card__hint', cred.account_hint));
      }
      card.append(head);

      const usedLabel = cred.linked_resource_names.length
        ? t('devicesPage.hub.credentials.usedBy', { resources: cred.linked_resource_names.join(' · ') })
        : t('devicesPage.hub.credentials.unused');
      card.append(el('p', 'rh-cred-card__meta devices-muted', usedLabel));
      if (cred.notes) {
        card.append(el('p', 'rh-cred-card__meta devices-muted', cred.notes));
      }

      if (editingId === cred.id && cred.managed && ports.onUpdate) {
        const form = el('form', 'rh-form rh-cred-edit-form');
        const nameIn = el('input', 'rh-form__input');
        nameIn.type = 'text';
        nameIn.required = true;
        nameIn.value = cred.name;

        const secretIn = el('input', 'rh-form__input');
        secretIn.type = 'password';
        secretIn.autocomplete = 'new-password';
        secretIn.placeholder = t('devicesPage.hub.credentials.rotatePlaceholder');

        const notesIn = el('input', 'rh-form__input');
        notesIn.type = 'text';
        notesIn.value = cred.notes ?? '';
        notesIn.placeholder = t('devicesPage.hub.fieldNotes');

        const grid = el('div', 'rh-form__grid');
        const addF = (lbl: string, ctrl: HTMLElement, full = false) => {
          const w = el('label', full ? 'rh-form__field rh-form__field--full' : 'rh-form__field');
          w.append(el('span', 'rh-form__label', lbl), ctrl);
          grid.append(w);
        };
        addF(t('devicesPage.hub.credentials.fieldName'), nameIn);
        addF(t('devicesPage.hub.fieldNotes'), notesIn);
        addF(t('devicesPage.hub.credentials.rotateLabel'), secretIn, true);
        form.append(grid);

        const acts = el('div', 'rh-form__actions');
        acts.append(
          createButton({
            label: t('common.cancel'),
            variant: 'ghost',
            size: 'sm',
            disabled: busy,
            onClick: () => { editingId = null; errorText = ''; render(); },
          }),
          createButton({
            label: t('devicesPage.hub.saveChanges'),
            variant: 'primary',
            size: 'sm',
            type: 'submit',
            disabled: busy,
          }),
        );
        form.append(acts);
        form.addEventListener('submit', async e => {
          e.preventDefault();
          if (busy || !ports.onUpdate) return;
          busy = true;
          errorText = '';
          render();
          try {
            const updated = await ports.onUpdate(cred.id, {
              name: nameIn.value.trim(),
              notes: notesIn.value.trim(),
              ...(secretIn.value ? { secret: secretIn.value } : {}),
              expected_version: cred.version,
            });
            list = list.map(item => (item.id === cred.id ? updated : item));
            editingId = null;
            toast(t('devicesPage.hub.credentials.updatedToast', { name: updated.name }), { variant: 'success' });
            await ports.onChanged?.();
          } catch (err) {
            errorText = err instanceof Error ? err.message : String(err);
          } finally {
            busy = false;
            render();
          }
        });
        card.append(form);
      } else {
        const actions = el('div', 'rh-cred-card__actions');
        if (cred.kind === 'google_oauth') {
          if (ports.onOpenColab) {
            actions.append(createButton({
              label: 'Google Colab',
              variant: 'secondary',
              size: 'sm',
              onClick: () => { dialog.close(); ports.onOpenColab?.(); },
            }));
          }
          if (ports.onOpenGdrive) {
            actions.append(createButton({
              label: 'Google Drive',
              variant: 'secondary',
              size: 'sm',
              onClick: () => { dialog.close(); ports.onOpenGdrive?.(); },
            }));
          }
        } else if (cred.managed && ports.canManage) {
          if (ports.onUpdate) {
            actions.append(createButton({
              label: t('devicesPage.hub.credentials.rotateBtn'),
              variant: 'secondary',
              size: 'sm',
              disabled: busy,
              onClick: () => { editingId = cred.id; creating = false; errorText = ''; render(); },
            }));
          }
          if (ports.onDelete) {
            actions.append(createButton({
              label: t('devicesPage.hub.actionDelete'),
              variant: 'danger',
              size: 'sm',
              disabled: busy,
              onClick: async () => {
                if (!ports.onDelete) return;
                busy = true;
                errorText = '';
                render();
                try {
                  await ports.onDelete(cred.id, false);
                  list = list.filter(item => item.id !== cred.id);
                  toast(t('devicesPage.hub.credentials.deletedToast', { name: cred.name }), { variant: 'info' });
                  await ports.onChanged?.();
                } catch (err) {
                  errorText = err instanceof Error ? err.message : String(err);
                } finally {
                  busy = false;
                  render();
                }
              },
            }));
          }
        }
        if (actions.childElementCount) card.append(actions);
      }
      cards.append(card);
    }
    body.append(cards);
  };

  render();
  void dialog.open().then(() => { ports.onClose?.(); });
  return () => { dialog.close(); };
}
