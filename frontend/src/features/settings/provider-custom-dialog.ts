/** Custom provider modal — replaces the legacy two-step window.prompt flow.
 *
 * Single cohesive warm-paper dialog with Base URL + optional API Key,
 * inline probe feedback, and zero explanatory prose.
 */
import {t} from '../../i18n';
import {createButton, createDialog, createField, setFieldError} from '../../ui';

export interface CustomProviderSubmitResult {
  baseUrl: string;
  apiKey: string;
}

export interface CustomProviderDialogPorts {
  onSubmit(payload: CustomProviderSubmitResult): Promise<void>;
}

let activeClose: (() => void) | null = null;

export function openCustomProviderDialog(ports: CustomProviderDialogPorts): void {
  activeClose?.();

  let busy = false;
  const form = document.createElement('form');
  form.className = 'stg-custom-provider-form';

  const urlField = createField({
    label: t('settings.customProviderUrlLabel'),
    required: true,
  });
  const urlInput = urlField.control as HTMLInputElement;
  urlInput.type = 'url';
  urlInput.autocomplete = 'off';
  urlInput.spellcheck = false;
  urlInput.placeholder = 'https://api.example.com/v1';

  const keyField = createField({
    label: t('settings.customProviderKeyLabel'),
  });
  const keyInput = keyField.control as HTMLInputElement;
  keyInput.type = 'password';
  keyInput.autocomplete = 'off';
  keyInput.spellcheck = false;
  keyInput.placeholder = t('settings.customProviderKeyPlaceholder');

  const errorLine = document.createElement('p');
  errorLine.className = 'stg-custom-provider-error';
  errorLine.setAttribute('role', 'status');

  const submitBtn = createButton({
    label: t('settings.customProviderSubmit'),
    variant: 'primary',
    type: 'submit',
  });
  const cancelBtn = createButton({
    label: t('settings.cancel'),
    variant: 'ghost',
    type: 'button',
    onClick: () => close(),
  });
  const actionsRow = document.createElement('div');
  actionsRow.className = 'ui-dialog__footer';
  actionsRow.append(cancelBtn, submitBtn);

  form.append(urlField.el, keyField.el, errorLine, actionsRow);

  const dialog = createDialog({
    title: t('settings.customProviderDialogTitle'),
    body: form,
    onClose: () => {
      activeClose = null;
      dialog.el.remove();
    },
  });
  dialog.el.classList.add('stg-custom-provider-dialog');

  function close() {
    if (busy) return;
    dialog.close();
  }
  activeClose = close;

  function setBusy(next: boolean) {
    busy = next;
    urlInput.disabled = next;
    keyInput.disabled = next;
    submitBtn.disabled = next;
    cancelBtn.disabled = next;
    submitBtn.textContent = next
      ? t('providerCatalog.discovering')
      : t('settings.customProviderSubmit');
  }

  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (busy) return;
    const baseUrl = urlInput.value.trim();
    const apiKey = keyInput.value.trim();
    setFieldError(urlField, '');
    errorLine.textContent = '';
    if (!baseUrl) {
      setFieldError(urlField, t('settings.customProviderUrlRequired'));
      urlInput.focus();
      return;
    }
    setBusy(true);
    try {
      await ports.onSubmit({baseUrl, apiKey});
      busy = false;
      dialog.close();
    } catch (error) {
      setBusy(false);
      errorLine.textContent = error instanceof Error && error.message
        ? error.message
        : String(error || t('providerCatalog.discoveryFailed'));
    }
  });

  document.body.append(dialog.el);
  dialog.open();
  urlInput.focus();
}
