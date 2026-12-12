/** OpenCode's Subscription Login card.
 *
 * OpenCode is a `local_cli` runtime: Tofu never holds its credential. Free
 * models work with the installed CLI signed out; Go models appear in the
 * CLI catalog after the user signs in with `opencode auth login`. The card
 * probes the CLI once, installs it one-click when missing (the server
 * downloads the verified official release), and publishes the catalog to
 * the model picker.
 */
import type {
  OpencodeModel, OpencodeState, createOauthEndpoints,
} from '../../api/endpoint-registry/oauth';
import {brandIconHtml} from '../../core/model-brand-icons';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createLifecycleScope, type LifecycleScope} from '../../lifecycle';
import {createButton} from '../../ui';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';

const INSTALL_COMMAND = 'curl -fsSL https://opencode.ai/install | bash';
const stateLabels = {
  unsupported: 'settings.oauthOpencodeUnsupported',
  missing_cli: 'settings.oauthOpencodeMissingCli',
  ready: 'settings.oauthOpencodeReady',
  unavailable: 'settings.oauthOpencodeUnavailable',
} as const;
type CardState = keyof typeof stateLabels;
let active: LifecycleScope | null = null;
let prepareDetail: (() => void) | null = null;

export function prepareOpencodeDetail(): void { prepareDetail?.(); }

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
  card.setAttribute('aria-label', 'OpenCode CLI');
  const header = document.createElement('div');
  header.className = 'oauth-provider-header';
  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml('opencode', 20);
  const name = document.createElement('h4');
  name.className = 'oauth-provider-name';
  name.tabIndex = -1;
  name.textContent = 'OpenCode CLI';
  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  const status = document.createElement('span');
  status.setAttribute('role', 'status');
  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';
  const install = createButton({label: t('settings.oauthOpencodeInstallRetry'), variant: 'primary', size: 'sm', wrap: true});
  const updateRuntime = createButton({label: t('settings.oauthOpencodeUpdateRuntime'), variant: 'primary', size: 'sm', wrap: true});
  const refresh = createButton({label: t('settings.oauthOpencodeRefresh'), size: 'sm', wrap: true});
  const manageModels = createButton({label: t('settings.oauthManageCliModels'), size: 'sm', wrap: true});
  install.hidden = true;
  updateRuntime.hidden = true;
  manageModels.hidden = true;
  actions.append(install, updateRuntime, refresh, manageModels);
  header.append(icon, name, method, status, actions);

  const account = document.createElement('p');
  account.className = 'oauth-provider-desc';
  account.setAttribute('aria-live', 'polite');
  const installNotice = document.createElement('p');
  installNotice.className = 'oauth-provider-desc';
  installNotice.setAttribute('aria-live', 'polite');
  const setup = document.createElement('p');
  setup.className = 'oauth-provider-desc';
  const stale = document.createElement('p');
  stale.className = 'oauth-provider-desc';
  card.append(header, account, installNotice, setup, stale);
  return {card, status, method, account, installNotice, setup, stale, install, updateRuntime, refresh, manageModels};
}

export function mountOpencodeCliCard(panel: HTMLElement, session: SettingsReadSession): LifecycleScope {
  const scope = createLifecycleScope();
  const {card, status, method, account, installNotice, setup, stale, install, updateRuntime, refresh, manageModels} = createCard();
  const current = () => !scope.signal.aborted && session.isCurrent() && card.isConnected;
  const api = () => (featureRegistry.Api as {oauth: ReturnType<typeof createOauthEndpoints>}).oauth;
  let state: CardState = 'unavailable';
  let pending: 'status' | 'install' | null = null;
  let models: OpencodeModel[] = [];
  let engineReady = true;
  let installFailed = false;
  let installMessage: (() => string) | null = null;
  // Install a missing CLI once per mount without asking, like Antigravity;
  // a refused or failed install stays visible and retryable.
  let autoInstallTried = false;

  function setInstallNotice(build: (() => string) | null) {
    installMessage = build;
    installNotice.textContent = build ? build() : '';
    installNotice.hidden = !build;
  }

  function render() {
    const badge = pending ? ' pending' : state === 'ready' ? ' authenticated' : '';
    status.className = `oauth-status-badge${badge}`;
    status.textContent = t(pending === 'status' ? 'settings.loadingStatus'
      : pending === 'install' ? 'settings.oauthOpencodeInstalling' : stateLabels[state]);
    install.hidden = !(state === 'missing_cli' && installFailed);
    install.disabled = pending !== null;
    const engineStale = state === 'ready' && !engineReady;
    stale.hidden = !engineStale;
    if (engineStale) stale.textContent = t('settings.oauthOpencodeEngineStale');
    updateRuntime.hidden = !engineStale;
    updateRuntime.disabled = pending !== null;
    refresh.disabled = pending !== null;
    manageModels.hidden = state !== 'ready';
    manageModels.disabled = pending !== null;
    account.hidden = state !== 'ready';
    if (state === 'ready') {
      account.textContent = t('settings.oauthOpencodeModelsReady', {
        count: models.length,
        freeCount: models.filter((m) => m.free).length,
      });
    }
    setup.hidden = !(state === 'missing_cli' && installFailed);
    if (!setup.hidden) {
      setup.textContent = t('settings.oauthOpencodeSetup', {command: INSTALL_COMMAND});
    }
  }
  function translate() {
    method.textContent = t('settings.subscriptionAccountMethodCli');
    refresh.textContent = t('settings.oauthOpencodeRefresh');
    manageModels.textContent = t('settings.oauthManageCliModels');
    install.textContent = t('settings.oauthOpencodeInstallRetry');
    updateRuntime.textContent = t('settings.oauthOpencodeUpdateRuntime');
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
      const result = await api().opencodeInstall({});
      if (!current()) return;
      usable = result.status === 'installed' || result.status === 'already';
      installFailed = !usable;
      if (usable) {
        const version = result.version || '';
        const path = result.executable || '';
        setInstallNotice(result.status === 'installed'
          ? () => t('settings.oauthOpencodeInstalled', {version, path})
          : () => t('settings.oauthOpencodeAlreadyInstalled', {path}));
      } else {
        setInstallNotice(result.status === 'unsupported'
          ? () => t('settings.oauthOpencodeInstallUnsupported')
          : () => t('settings.oauthOpencodeInstallFailed'));
      }
    } catch {
      if (!current()) return;
      installFailed = true;
      setInstallNotice(() => t('settings.oauthOpencodeInstallFailed'));
    } finally {
      pending = null;
      if (current()) render();
    }
    if (usable && current()) void run('status');
  }

  async function run(action: 'status', forceRefresh = false): Promise<void> {
    if (!current() || pending) return;
    pending = action;
    render();
    try {
      const result = await api().opencodeStatus({
        signal: scope.signal,
        ...(forceRefresh ? {query: {refresh: '1'}} : {}),
      });
      if (!current()) return;
      state = (Object.hasOwn(stateLabels, result.state) ? result.state : 'unavailable') as CardState;
      engineReady = result.engineReady !== false;
      models = Array.isArray(result.models) ? result.models : [];
      if (state === 'ready' && models.length > 0) {
        window.dispatchEvent(new CustomEvent('tofu:ext-models', {
          detail: {
            runtime: 'opencode_acp',
            subscription: 'opencode',
            label: 'OpenCode (CLI)',
            brand: 'opencode',
            connected: true,
            refreshing: false,
            models,
          },
        }));
        notifyModelRoutingChanged();
      }
    } catch {
      if (!current()) return;
      state = 'unavailable';
    } finally {
      pending = null;
      if (current()) render();
    }
    if (action === 'status') prepareDetail?.();
  }

  prepareDetail = () => {
    if (!current() || panel.hidden || pending) return;
    if (state === 'missing_cli' && !autoInstallTried) {
      autoInstallTried = true;
      void installCli();
    }
  };
  scope.add(() => { prepareDetail = null; card.remove(); });
  scope.listen(session.scope.signal, 'abort', () => scope.destroy(), {once: true});
  scope.listen(window, 'tofu:language-change', translate);
  scope.listen(refresh, 'click', () => { void run('status', true); });
  scope.listen(manageModels, 'click', () => {
    (featureRegistry as unknown as {_openProviderFromSubscription?: (id: string) => void})
      ._openProviderFromSubscription?.('local_cli:opencode');
  });
  scope.listen(install, 'click', () => { void installCli(); });
  scope.listen(updateRuntime, 'click', () => {
    (globalThis as {restartServer?: () => void}).restartServer?.();
  });
  setInstallNotice(null);
  translate();
  panel.replaceChildren(card);
  void run('status', false);
  return scope;
}

export function syncOpencodeAccountTab(tab: string): void {
  if (tab !== 'oauth') { active?.destroy(); return; }
  if (active) return;
  const session = currentSettingsReadSession();
  const panel = document.getElementById('oauthDetailOpencode');
  if (!session?.isCurrent() || !panel) return;
  active = mountOpencodeCliCard(panel, session);
  active.add(() => { active = null; });
}
