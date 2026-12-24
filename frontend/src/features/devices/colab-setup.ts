/** Local BYO preview. Only the server accepts and persists a client. */
import { copyTextToClipboard } from '../../core/clipboard';
import { t } from '../../i18n';
import { createAlert, createButton, createField, toast } from '../../ui';
import { el } from './dom';
import type { ColabConfigPayload } from './colab';

export interface ColabIssue {
  code: string;
  reason?: string;
  detail?: string;
  expected_redirect_uri?: string;
  action_url?: string;
}

export function issueFrom(failure: unknown): ColabIssue {
  const error = failure as {
    problem?: ColabIssue;
    body?: ColabIssue;
    code?: string;
    detail?: string;
    message?: string;
  } | undefined;
  const fallbackMessage = typeof error?.message === 'string' && error.message.trim()
    ? error.message.trim()
    : undefined;
  if (error?.problem) {
    return error.problem.detail || !fallbackMessage
      ? error.problem
      : { ...error.problem, detail: fallbackMessage };
  }
  if (error?.body?.code) {
    return error.body.detail || !fallbackMessage
      ? error.body
      : { ...error.body, detail: fallbackMessage };
  }
  if (error?.code) {
    return {
      ...(error as ColabIssue),
      detail: error.detail || fallbackMessage,
    };
  }
  return { code: 'unavailable', detail: fallbackMessage };
}

export function copyRow(uri: string): HTMLElement {
  const row = el('div', 'rh-colab__copy-row');
  const copy = createButton({
    label: t('devicesPage.wizard.copy'), variant: 'secondary', size: 'sm',
    onClick: async () => {
      if (await copyTextToClipboard(uri)) {
        copy.textContent = t('devicesPage.wizard.copied');
      } else {
        toast(uri, { variant: 'info' });
      }
    },
  });
  const code = el('code', 'rh-colab__uri');
  for (const segment of uri.split(/(?=\/api\/|\/resources\/|\/oauth\/)/)) {
    if (code.childNodes.length) code.append(el('wbr'));
    code.append(segment);
  }
  row.append(code, copy);
  return row;
}

function link(label: string, href: string): HTMLAnchorElement {
  const a = el('a', 'rh-colab__ext-link', label);
  a.target = '_blank';
  a.rel = 'noopener noreferrer';
  a.href = href;
  return a;
}

function configMessage(reason?: string): string {
  switch (reason) {
    case 'MISSING_CLIENT_ID': return t('devicesPage.colab.missingId');
    case 'MISSING_CLIENT_SECRET': return t('devicesPage.colab.missingSecret');
    case 'INVALID_JSON': case 'INVALID_SCHEMA': return t('devicesPage.colab.invalidJson');
    case 'INVALID_PROJECT_ID': return t('devicesPage.colab.invalidProject');
    case 'CLIENT_REVOKED': return t('devicesPage.colab.revoked');
    default: return t('devicesPage.colab.rejected');
  }
}

export function recovery(issue: ColabIssue, retry: () => void): HTMLElement {
  const panel = el('div', 'rh-colab__step');
  const alert = (title: string) => panel.append(createAlert({ title, variant: 'error' }).el);
  switch (issue.code) {
    case 'COLAB_API_DISABLED': {
      alert(t('devicesPage.colab.disabled'));
      const address = issue.action_url || '';
      const actions = el('div', 'rh-colab__actions');
      if (/^https:\/\/console\.cloud\.google\.com\/apis\/library\/colaboratory\.googleapis\.com(?:\?project=[\w-]+)?$/.test(address)) {
        actions.append(link(t('devicesPage.colab.enableApi'), address));
      }
      actions.append(createButton({ label: t('devicesPage.colab.enabledRetry'), onClick: retry }));
      panel.append(actions);
      break;
    }
    case 'ACCESS_DENIED_TEST_USER': {
      const steps = el('ol', 'rh-colab__lead');
      const audience = el('li');
      audience.append(link(t('devicesPage.colab.testUser'), 'https://console.cloud.google.com/auth/audience'));
      steps.append(audience, el('li', '', t('devicesPage.colab.continueConsent')));
      panel.append(steps);
      break;
    }
    case 'REDIRECT_URI_MISMATCH':
      alert(t('devicesPage.colab.consoleHint'));
      if (issue.expected_redirect_uri) panel.append(copyRow(issue.expected_redirect_uri));
      break;
    case 'INVALID_CLIENT_CONFIG': alert(configMessage(issue.reason)); break;
    case 'invalid_oauth_state': case 'invalid_authorization_code':
    case 'colab_grant_invalid': case 'colab_oauth_unavailable':
      alert(t('devicesPage.colab.authorizationFailed')); break;
    default: {
      alert(issue.detail || t('devicesPage.resources.unavailable'));
      const actions = el('div', 'rh-colab__actions');
      actions.append(createButton({ label: t('devicesPage.retry'), size: 'sm', onClick: retry }));
      panel.append(actions);
    }
  }
  return panel;
}

export function newDraft() {
  return { manual: false, json: '', id: '', secret: '', project: '' };
}
type Draft = ReturnType<typeof newDraft>;

function inspect(draft: Draft, uri: string) {
  let { id, secret, project } = draft;
  let warning = false;
  if (!draft.manual) {
    try {
      const root = JSON.parse(draft.json);
      if (root.web && root.installed) return { error: 'INVALID_SCHEMA' };
      const entry = root.web ?? root.installed ?? root;
      id = typeof entry.client_id === 'string' ? entry.client_id.trim() : '';
      secret = typeof entry.client_secret === 'string' ? entry.client_secret.trim() : '';
      project = typeof entry.project_id === 'string' ? entry.project_id.trim() : '';
      warning = Array.isArray(entry.redirect_uris) && !entry.redirect_uris.includes(uri);
    } catch { return { error: 'INVALID_JSON' }; }
  }
  if (!id.trim()) return { error: 'MISSING_CLIENT_ID' };
  if (!secret.trim()) return { error: 'MISSING_CLIENT_SECRET' };
  if (project && !/^[a-zA-Z0-9-]+$/.test(project)) return { error: 'INVALID_PROJECT_ID' };
  const shortId = id.length > 16 ? id.slice(0, 8) + '…' + id.slice(-6) : id;
  return { preview: 'project_id ' + (project || '—') + ' · Client ID ' + shortId + ' · Client Secret ••••••••', warning };
}

export function byoForm(draft: Draft, uri: string, busy: boolean,
  save: (payload: ColabConfigPayload) => void, render: () => void): HTMLElement {
  const wrap = el('div', 'rh-colab__setup');
  function step(num: string, title: string) {
    const section = el('section', 'rh-colab__step');
    const head = el('div', 'rh-colab__step-head');
    head.append(el('span', 'rh-colab__step-num', num), el('strong', '', title));
    section.append(head);
    wrap.append(section);
    return section;
  }
  const callback = step('1', t('devicesPage.colab.stepRedirect'));
  callback.append(copyRow(uri), el('span', 'devices-muted', t('devicesPage.colab.consoleHint')),
    link(t('devicesPage.colab.testUser'), 'https://console.cloud.google.com/auth/audience'),
    link(t('devicesPage.colab.openConsole'), 'https://console.cloud.google.com/auth/clients'));
  const fields = step('2', t('devicesPage.colab.stepCredentials'));
  const tabs = el('div', 'rh-colab__mode-tabs');
  for (const manual of [false, true]) {
    tabs.append(createButton({
      label: t(manual ? 'devicesPage.colab.modeManual' : 'devicesPage.colab.modeJson'),
      variant: draft.manual === manual ? 'primary' : 'ghost', size: 'sm', disabled: busy,
      onClick: () => { draft.manual = manual; render(); },
    }));
  }
  fields.append(tabs);
  const status = el('div', 'rh-colab__preview');
  status.setAttribute('aria-live', 'polite');
  const submit = createButton({
    label: t('devicesPage.colab.saveConfig'), variant: 'primary',
    onClick: () => {
      const payload = draft.manual
        ? { client_id: draft.id.trim(), client_secret: draft.secret.trim(), project_id: draft.project.trim() || undefined }
        : { google_json: draft.json.trim() };
      save({ ...payload, redirect_uri: uri });
    },
  });
  function update() {
    const state = inspect(draft, uri);
    submit.disabled = busy || !!state.error;
    status.replaceChildren();
    if (draft.manual ? !draft.id && !draft.secret && !draft.project : !draft.json.trim()) return;
    if (state.error) status.append(el('span', 'devices-warn', configMessage(state.error)));
    if (state.preview) status.append(el('code', '', state.preview));
    if (state.warning) status.append(createAlert({ variant: 'warning', title: t('devicesPage.colab.uriWarning') }).el);
  }
  if (draft.manual) {
    fields.append(el('span', 'devices-muted', t('devicesPage.colab.manualHint')));
    for (const [key, label] of [['id', 'Client ID'], ['secret', 'Client Secret'], ['project', 'Project ID']] as const) {
      const input = el('input', 'rh-colab__input');
      input.type = key === 'secret' ? 'password' : 'text';
      input.autocomplete = 'off';
      input.value = draft[key];
      input.disabled = busy;
      input.addEventListener('input', () => { draft[key] = input.value; update(); });
      fields.append(createField({ label, control: input, size: 'sm', required: key !== 'project' }).el);
    }
  } else {
    const row = el('div', 'rh-colab__upload-row');
    const file = el('input', 'rh-colab__file-input');
    file.type = 'file';
    file.accept = '.json,application/json';
    const area = el('textarea', 'rh-colab__textarea');
    area.rows = 2;
    area.spellcheck = false;
    area.disabled = busy;
    area.placeholder = '{"web":{"client_id":"…","client_secret":"…"}}';
    area.setAttribute('aria-label', t('devicesPage.colab.dropJson'));
    area.value = draft.json;
    let revision = 0;
    area.addEventListener('input', () => { revision++; draft.json = area.value; update(); });
    async function read(input?: File) {
      if (!input || busy) return;
      const current = ++revision;
      let raw = '';
      try { if (/\.json$/i.test(input.name)) raw = await input.text(); } catch { /* invalid file */ }
      if (current !== revision || !fields.isConnected) return;
      draft.json = area.value = raw;
      update();
      if (!raw) status.textContent = t('devicesPage.colab.invalidJson');
    }
    file.addEventListener('change', () => { void read(file.files?.[0]); file.value = ''; });
    fields.addEventListener('dragover', event => {
      if (event.dataTransfer?.types.includes('Files')) event.preventDefault();
    });
    fields.addEventListener('drop', event => {
      if (!event.dataTransfer?.files.length) return;
      event.preventDefault();
      void read(event.dataTransfer.files[0]);
    });
    row.append(file, createButton({ label: t('devicesPage.colab.uploadJson'), size: 'sm', disabled: busy,
      variant: 'secondary', onClick: () => file.click() }), el('span', 'devices-muted', t('devicesPage.colab.dropJson')));
    fields.append(row, area);
  }
  fields.append(status, el('span', 'devices-muted', t('devicesPage.colab.autoEnable')));
  wrap.append(submit);
  update();
  return wrap;
}
