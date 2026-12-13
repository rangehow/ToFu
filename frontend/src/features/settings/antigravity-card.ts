/** Antigravity's Subscription Login account card.
 *
 * Antigravity is a subscription product, but Google prohibits third-party
 * login and publishes no third-party quota API. The card therefore connects
 * the official CLI's Google session (the credential stays in Google's
 * keyring), verifies it by opening an authenticated ACP session, records the
 * verified host-profile binding, and states why no numeric quota is shown.
 * The one-off prompt capability lives under Settings → MCP, not here.
 */
import type {
  AntigravityModel, AntigravityState, createOauthEndpoints,
} from '../../api/endpoint-registry/oauth';
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createLifecycleScope, type LifecycleScope} from '../../lifecycle';
import {createButton} from '../../ui';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';
import {renderSubscriptionGuide} from './subscription-guides';

const LOGIN_COMMAND = 'agy acp --login';
const stateLabels = {
  unsupported: 'settings.oauthAntigravityUnsupported',
  missing_cli: 'settings.oauthAntigravityMissingCli',
  login_required: 'settings.oauthNotLoggedIn',
  ready: 'settings.oauthAntigravityReady',
  unavailable: 'settings.oauthAntigravityUnavailable',
} as const;
let active: LifecycleScope | null = null;
let prepareDetail: (() => void) | null = null;

export function prepareAntigravityDetail(): void { prepareDetail?.(); }

function notifyModelRoutingChanged(): void {
  const registry = featureRegistry as unknown as {
    _loadModelRoutingAuthority?: (preserveDraft?: boolean) => Promise<unknown>;
    _refreshSubscriptionModelCatalog?: () => Promise<unknown>;
  };
  try {
    void registry._loadModelRoutingAuthority?.(true);
  } catch { /* non-fatal when Providers tab is closed */ }
  try {
    void registry._refreshSubscriptionModelCatalog?.();
  } catch { /* non-fatal */ }
}

function createCard() {
  const card = document.createElement('section');
  card.className = 'oauth-provider-card';
  card.setAttribute('aria-label', 'Antigravity');
  const header = document.createElement('div');
  header.className = 'oauth-provider-header';
  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml('antigravity', 20);
  const name = document.createElement('h3');
  name.className = 'oauth-provider-name';
  name.tabIndex = -1;
  name.textContent = 'Antigravity';
  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  const status = document.createElement('span');
  status.setAttribute('role', 'status');
  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';
  const connect = createButton({label: t('settings.oauthAntigravityConnect'), variant: 'primary', size: 'sm', wrap: true});
  const cancel = createButton({label: t('common.cancel'), size: 'sm', wrap: true});
  const logout = createButton({label: t('settings.oauthAntigravityDisconnect'), variant: 'danger', size: 'sm', wrap: true});
  const install = createButton({label: t('settings.oauthAntigravityInstallRetry'), size: 'sm', wrap: true});
  const refresh = createButton({label: t('settings.providerRefreshCliModels'), size: 'sm', wrap: true});
  const manageModels = createButton({label: t('settings.oauthManageCliModels'), size: 'sm', wrap: true});
  install.hidden = true;
  manageModels.hidden = true;
  actions.append(connect, cancel, logout, install, refresh, manageModels);
  header.append(icon, name, method, status, actions);

  const account = document.createElement('p');
  account.className = 'oauth-provider-desc';
  account.setAttribute('aria-live', 'polite');
  const guideHost = document.createElement('div');
  guideHost.className = 'oauth-guide-host';
  const quota = document.createElement('p');
  quota.className = 'oauth-provider-desc';
  const installNotice = document.createElement('p');
  installNotice.className = 'oauth-provider-desc';
  installNotice.setAttribute('aria-live', 'polite');
  const browserHint = document.createElement('p');
  browserHint.className = 'oauth-provider-desc';
  const setup = document.createElement('p');
  setup.className = 'oauth-provider-desc';
  card.append(header, account, guideHost, quota, installNotice, browserHint, setup);
  return {card, icon, status, method, account, guideHost, quota, installNotice,
    browserHint, setup, connect, cancel, logout, install, refresh, manageModels};
}

function mountCard(panel: HTMLElement, session: SettingsReadSession): LifecycleScope {
  const scope = createLifecycleScope();
  const {card, status, method, account, guideHost, quota, installNotice,
    browserHint, setup, connect, cancel, logout, install, refresh, manageModels} = createCard();
  const current = () => !scope.signal.aborted && session.isCurrent() && card.isConnected;
  const api = () => (featureRegistry.Api as {oauth: ReturnType<typeof createOauthEndpoints>}).oauth;
  let state: AntigravityState = 'unavailable';
  let pending: 'status' | 'install' | 'login' | 'verify' | 'logout' | null = null;
  let models: AntigravityModel[] = [];
  let browserLoginAvailable = false;
  let actionRequest: AbortController | null = null;
  // The card installs a missing vendor CLI once per mount, without asking:
  // a refused or failed install stays visible and retryable.
  let autoInstallTried = false;
  let installFailed = false;
  let installMessage: (() => string) | null = null;

  function setInstallNotice(build: (() => string) | null) {
    installMessage = build;
    installNotice.textContent = build ? build() : '';
    installNotice.hidden = !build;
  }

  function render() {
    const badge = pending ? ' pending' : state === 'ready' ? ' authenticated' : '';
    status.className = `oauth-status-badge${badge}`;
    status.textContent = t(pending === 'status' || pending === 'verify' ? 'settings.loadingStatus'
      : pending === 'install' ? 'settings.oauthAntigravityInstalling'
      : pending === 'login' ? 'settings.oauthWaitingAuth'
      : pending === 'logout' ? 'settings.oauthAntigravityDisconnecting' : stateLabels[state]);
    const canConnect = state === 'login_required' && browserLoginAvailable;
    connect.hidden = !canConnect || pending === 'login';
    connect.disabled = pending !== null;
    cancel.hidden = pending !== 'login';
    logout.hidden = state !== 'ready' || pending !== null;
    logout.disabled = pending !== null;
    browserHint.hidden = !canConnect;
    const command = state === 'missing_cli'
      ? 'curl -fsSL https://antigravity.google/cli/install.sh | bash' : LOGIN_COMMAND;
    setup.textContent = state === 'missing_cli' ? t('settings.oauthAntigravitySetup', {command}) : command;
    // The manual command is the fallback, not the first instruction.
    setup.hidden = !((state === 'missing_cli' && installFailed)
      || (state === 'login_required' && !canConnect));
    install.hidden = !(state === 'missing_cli' && installFailed);
    install.disabled = pending !== null;
    refresh.disabled = pending !== null;
    manageModels.hidden = state !== 'ready';
    manageModels.disabled = pending !== null;
    account.hidden = state !== 'ready' && state !== 'login_required';
    account.textContent = state === 'ready'
      ? t('settings.oauthAntigravityAccountReady', {count: models.length})
      : t('settings.oauthAntigravityAccountUnconnected');
    quota.hidden = state !== 'ready';
    quota.textContent = t('settings.oauthAntigravityQuotaCliOnly');
    renderSubscriptionGuide(guideHost, {
      provider: 'antigravity',
      connected: state === 'ready',
    });
  }
  function translate() {
    method.textContent = t('settings.subscriptionAccountMethodCli');
    browserHint.textContent = t('settings.oauthAntigravityBrowserHint');
    connect.textContent = t('settings.oauthAntigravityConnect');
    cancel.textContent = t('common.cancel');
    logout.textContent = t('settings.oauthAntigravityDisconnect');
    refresh.textContent = t('settings.providerRefreshCliModels');
    manageModels.textContent = t('settings.oauthManageCliModels');
    install.textContent = t('settings.oauthAntigravityInstallRetry');
    if (installMessage) installNotice.textContent = installMessage();
    render();
  }
  async function installCli(): Promise<void> {
    if (!current() || pending) return;
    pending = 'install';
    installFailed = false;
    setInstallNotice(null);
    render();
    let usable = false;
    try {
      // No view signal: a host install is an accepted change that must settle
      // even if this opening retires. The server bounds it.
      const result = await api().antigravityInstall({});
      if (!current()) return;
      usable = result.status === 'installed' || result.status === 'already';
      installFailed = !usable;
      if (usable) {
        const version = result.version || '';
        const path = result.executable || '';
        setInstallNotice(result.status === 'installed'
          ? () => t('settings.oauthAntigravityInstalled', {version, path})
          : () => t('settings.oauthAntigravityAlreadyInstalled', {path}));
      } else {
        setInstallNotice(result.status === 'unsupported'
          ? () => t('settings.oauthAntigravityInstallUnsupported')
          : () => t('settings.oauthAntigravityInstallFailed'));
      }
    } catch {
      if (!current()) return;
      installFailed = true;
      setInstallNotice(() => t('settings.oauthAntigravityInstallFailed'));
    } finally {
      pending = null;
      if (current()) render();
    }
    if (usable && current()) void run('status');
  }

  async function run(action: 'status' | 'login' | 'verify' | 'logout') {
    if (!current() || pending) return;
    const request = action === 'login' || action === 'logout' ? new AbortController() : null;
    const abort = () => request?.abort();
    if (request) scope.signal.addEventListener('abort', abort, {once: true});
    actionRequest = request;
    pending = action;
    render();
    let next: 'verify' | null = null;
    try {
      const options = {signal: request?.signal ?? scope.signal};
      const result = action === 'login' ? await api().antigravityLogin(options)
        : action === 'logout' ? await api().antigravityLogout(options)
        : action === 'verify' ? await api().antigravityVerify(options)
        : await api().antigravityStatus(options);
      if (!current() || request?.signal.aborted) return;
      state = Object.hasOwn(stateLabels, result.state) ? result.state : 'unavailable';
      browserLoginAvailable = result.browser_login_available === true;
      models = Array.isArray(result.models) ? result.models : [];
      if (action === 'login' && state === 'ready') next = 'verify';
      if (action === 'logout' && state === 'login_required') models = [];
      if (action === 'verify' || action === 'logout' || (action === 'status' && state === 'ready' && models.length > 0)) {
        window.dispatchEvent(new CustomEvent('tofu:ext-models', {
          detail: {
            runtime: 'acp',
            subscription: 'antigravity',
            label: 'Antigravity (CLI)',
            brand: 'antigravity',
            connected: state === 'ready',
            refreshing: false,
            models,
          },
        }));
        notifyModelRoutingChanged();
      }
    } catch {
      if (!current() || request?.signal.aborted) return;
      state = 'unavailable';
    } finally {
      if (request) scope.signal.removeEventListener('abort', abort);
      actionRequest = null;
      pending = null;
      if (current()) render();
    }
    if (next && current()) void run(next);
    // The directory opens detail immediately after the first status read; a
    // pending retirement used to swallow that one prepare call.
    if (action === 'status') prepareDetail?.();
  }

  prepareDetail = () => {
    if (!current() || panel.hidden || pending) return;
    if (state === 'missing_cli' && !autoInstallTried) {
      autoInstallTried = true;
      void installCli();
      return;
    }
    // Opening the account card is the explicit possession proof; the tile's
    // read-only status probe never writes the binding.
    if (state === 'ready') void run('verify');
  };
  scope.add(() => { prepareDetail = null; card.remove(); });
  scope.listen(session.scope.signal, 'abort', () => scope.destroy(), {once: true});
  scope.listen(window, 'tofu:language-change', translate);
  scope.listen(refresh, 'click', () => { void run('verify'); });
  scope.listen(manageModels, 'click', () => {
    (featureRegistry as unknown as {_openProviderFromSubscription?: (id: string) => void})
      ._openProviderFromSubscription?.('local_cli:antigravity');
  });
  scope.listen(install, 'click', () => { void installCli(); });
  scope.listen(connect, 'click', () => { void run('login'); });
  scope.listen(cancel, 'click', () => actionRequest?.abort());
  scope.listen(logout, 'click', () => { void run('logout'); });
  setInstallNotice(null);
  translate();
  panel.prepend(card);
  // Status is read-only: simply viewing the directory must not mutate the
  // owner's account binding. /verify runs when the detail is opened.
  void run('status');
  return scope;
}

export function syncAntigravityAccountTab(tab: string): void {
  if (tab !== 'oauth') { active?.destroy(); return; }
  if (active) return;
  const session = currentSettingsReadSession();
  const panel = document.getElementById('oauthDetailAntigravity');
  if (!session?.isCurrent() || !panel) return;
  active = mountCard(panel, session);
  active.add(() => { active = null; });
}
