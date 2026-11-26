/** Antigravity's one-off prompt card under Settings → MCP.
 *
 * This is the capability surface (send one text turn through the official
 * Google CLI). The subscription account, CLI installation, credential
 * verification and the quota explanation live on Settings → Subscription
 * Login → Antigravity; this card only reports readiness and sends an explicit
 * prompt. It never signs in, installs, or writes an account binding.
 */
import {ApiError} from '../../api/errors';
import type {AntigravityState, createOauthEndpoints} from '../../api/endpoint-registry/oauth';
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createLifecycleScope, type LifecycleScope} from '../../lifecycle';
import {createButton, createField, setFieldError} from '../../ui';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';

const LOGIN_COMMAND = 'agy acp --login';
const stateLabels = {
  unsupported: 'settings.oauthAntigravityUnsupported',
  missing_cli: 'settings.oauthAntigravityMissingCli',
  login_required: 'settings.oauthNotLoggedIn',
  ready: 'settings.oauthAntigravityReady',
  unavailable: 'settings.oauthAntigravityUnavailable',
} as const;
let active: LifecycleScope | null = null;

function createCard() {
  const card = document.createElement('section');
  card.className = 'oauth-provider-card';
  card.setAttribute('aria-label', 'Antigravity prompt');
  const header = document.createElement('div');
  header.className = 'oauth-provider-header';
  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml('antigravity', 20);
  const name = document.createElement('h3');
  name.className = 'oauth-provider-name';
  name.textContent = 'Antigravity';
  const status = document.createElement('span');
  status.setAttribute('role', 'status');
  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';
  const refresh = createButton({label: t('settings.oauthAntigravityRefresh'), size: 'sm', wrap: true});
  actions.append(refresh);
  header.append(icon, name, status, actions);

  const accountHint = document.createElement('p');
  accountHint.className = 'oauth-provider-desc';
  const setup = document.createElement('p');
  setup.className = 'oauth-provider-desc';
  const form = document.createElement('form');
  const fields = document.createElement('div');
  fields.className = 'ui-stack ui-stack--bounded';
  const prompt = document.createElement('textarea');
  prompt.className = 'ui-input';
  prompt.rows = 3;
  const field = createField({label: t('settings.oauthAntigravityPrompt'), control: prompt});
  const disclosure = document.createElement('p');
  disclosure.className = 'ui-field__hint ui-text-block';
  const sendRow = document.createElement('div');
  sendRow.className = 'ui-row';
  const send = createButton({label: t('settings.oauthAntigravitySend'), variant: 'primary',
    size: 'sm', type: 'submit', wrap: true});
  sendRow.append(send);
  const output = document.createElement('pre');
  output.className = 'ui-text-block';
  output.setAttribute('aria-live', 'polite');
  fields.append(field.el, disclosure, sendRow, output);
  form.append(fields);
  card.append(header, accountHint, setup, form);
  return {card, status, accountHint, setup, refresh, form, prompt, field,
    disclosure, send, output};
}

function mountCard(panel: HTMLElement, session: SettingsReadSession): LifecycleScope {
  const scope = createLifecycleScope();
  const {card, status, accountHint, setup, refresh, form, prompt, field,
    disclosure, send, output} = createCard();
  const current = () => !scope.signal.aborted && session.isCurrent() && card.isConnected;
  const api = () => (featureRegistry.Api as {oauth: ReturnType<typeof createOauthEndpoints>}).oauth;
  let state: AntigravityState = 'unavailable';
  let pending: 'status' | 'prompt' | null = null;
  let invalidPrompt = false;

  function updateSend() { send.disabled = pending !== null || prompt.value.trim() === ''; }
  function render() {
    const badge = pending ? ' pending' : state === 'ready' ? ' authenticated' : '';
    status.className = `oauth-status-badge${badge}`;
    status.textContent = t(pending === 'status' ? 'settings.loadingStatus'
      : pending === 'prompt' ? 'settings.oauthAntigravitySending' : stateLabels[state]);
    const command = state === 'missing_cli'
      ? 'curl -fsSL https://antigravity.google/cli/install.sh | bash' : LOGIN_COMMAND;
    setup.textContent = state === 'missing_cli'
      ? t('settings.oauthAntigravitySetup', {command}) : command;
    // Installation and sign-in belong to the subscription card; this card
    // only names the manual command when it is not ready.
    setup.hidden = state !== 'missing_cli' && state !== 'login_required';
    form.hidden = state !== 'ready';
    refresh.disabled = pending !== null;
    prompt.readOnly = pending !== null;
    updateSend();
  }
  function updateFieldError(invalid: boolean) {
    invalidPrompt = invalid;
    setFieldError(field, invalid ? t('settings.oauthAntigravityInvalidPrompt') : null);
  }
  function translate() {
    accountHint.textContent = t('settings.oauthAntigravityPromptAccountHint');
    disclosure.textContent = t('settings.oauthAntigravityDisclosure');
    refresh.textContent = t('settings.oauthAntigravityRefresh');
    send.textContent = t('settings.oauthAntigravitySend');
    field.el.querySelector('label')!.textContent = t('settings.oauthAntigravityPrompt');
    updateFieldError(invalidPrompt);
    render();
  }
  async function run(action: 'status' | 'prompt', promptText = '') {
    if (!current() || pending) return;
    const sending = action === 'prompt';
    pending = action;
    updateFieldError(false);
    if (sending) output.textContent = '';
    render();
    try {
      const result = sending ? await api().antigravityPrompt(promptText, {signal: scope.signal})
        : await api().antigravityStatus({signal: scope.signal});
      if (!current()) return;
      state = Object.hasOwn(stateLabels, result.state) ? result.state : 'unavailable';
      if (sending && state === 'ready') {
        if ('text' in result && typeof result.text === 'string') {
          output.textContent = result.text;
          prompt.value = '';
        } else state = 'unavailable';
      }
    } catch (error) {
      if (!current()) return;
      if (sending && error instanceof ApiError && error.status === 400) updateFieldError(true);
      else state = 'unavailable';
    } finally {
      pending = null;
      if (current()) render();
    }
  }

  scope.add(() => { card.remove(); });
  scope.listen(session.scope.signal, 'abort', () => scope.destroy(), {once: true});
  scope.listen(window, 'tofu:language-change', translate);
  scope.listen(refresh, 'click', () => { void run('status'); });
  scope.listen(prompt, 'input', () => { updateFieldError(false); updateSend(); });
  scope.listen(form, 'submit', event => {
    event.preventDefault();
    if (state === 'ready' && prompt.value.trim()) void run('prompt', prompt.value);
  });
  translate();
  panel.append(card);
  void run('status');
  return scope;
}

export function syncAntigravityPromptTab(tab: string): void {
  if (tab !== 'mcp') { active?.destroy(); return; }
  if (active) return;
  const session = currentSettingsReadSession();
  const panel = document.getElementById('mcpLocalAppAntigravity');
  if (!session?.isCurrent() || !panel) return;
  active = mountCard(panel, session);
  active.add(() => { active = null; });
}
