/** Present retained Kimi OAuth status and sign-out alongside the plan-key accounts. */
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {brandIconHtml} from '../../core/model-brand-icons';
import {captureOAuthPanel} from './oauth-panel-lifetime';
import {currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';

const PROVIDER = 'kimi';

interface AccountSummary {
  revision: number;
  total: number;
  ready: number;
  source: 'directory' | 'inventory';
}

interface Presentation {
  oauth?: KimiCodeStatus;
  accounts?: AccountSummary;
}

// These are presentation inputs for one Settings opening. The directory
// and account controller still own their respective reads and settlement.
const openingPresentations = new WeakMap<SettingsReadSession, Presentation>();

function currentPresentation(): Presentation | undefined {
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return undefined;
  let presentation = openingPresentations.get(session);
  if (!presentation) {
    presentation = {};
    openingPresentations.set(session, presentation);
  }
  return presentation;
}


export interface KimiCodeStatus {
  status?: string;
  authenticated?: boolean;
  provider_ready?: boolean;
  model_count?: number;
  expire?: number | null;
  auth_issue?: string;
}
/** Retained-runtime ports, passed per call until the OAuth presenter migrates. */
export interface KimiCodePorts {
  refreshCatalog(session: unknown): Promise<unknown> | null;
}
interface Globals {
  Api: {oauth: {
    logoutPost(provider: string): Promise<Response | null>;
  }};
  showConfirm(message: string, options?: {danger: boolean}): Promise<boolean>;
  showAlert(message: string): unknown;
}
const globals = () => featureRegistry as unknown as Globals;
const byId = <T extends HTMLElement>(id: string) => document.getElementById(id) as T | null;

function show(element: HTMLElement | null, visible: boolean): void {
  if (element) element.style.display = visible ? '' : 'none';
}

function expiryLabel(seconds: unknown): string {
  const value = Number(seconds);
  if (!Number.isFinite(value) || value <= 0) return '';
  try {
    return new Date(value * 1000).toLocaleString(document.documentElement.lang || undefined, {
      dateStyle: 'medium', timeStyle: 'short'});
  } catch { return ''; }
}

function paintBadge(status: KimiCodeStatus | undefined, accounts: AccountSummary | undefined): void {
  const badge = byId('oauthKimiStatus');
  if (!badge) return;
  badge.title = '';
  if (accounts?.total && !status?.authenticated) {
    badge.textContent = accounts.ready === accounts.total
      ? t('settings.subscriptionAccountCount', {n: accounts.total})
      : t('settings.subscriptionAccountCountReady', {n: accounts.total, ready: accounts.ready});
    badge.className = 'oauth-status-badge ' + (accounts.ready ? 'authenticated' : 'error');
  } else if (status?.authenticated) {
    const ready = status.provider_ready !== false;
    badge.textContent = ready ? t('settings.oauthModelsReady', {n: status.model_count || 0})
      : t('settings.oauthAutomaticRecovery');
    badge.className = 'oauth-status-badge ' + (ready ? 'authenticated' : 'pending');
  } else if (status?.status === 'error' || status?.auth_issue) {
    badge.textContent = t('settings.oauthError');
    badge.className = 'oauth-status-badge error';
  } else {
    badge.textContent = t('settings.oauthNotLoggedIn');
    badge.className = 'oauth-status-badge';
  }
}

function renderAccounts(summary: AccountSummary): void {
  const presentation = currentPresentation();
  if (!presentation) return;
  const previous = presentation.accounts;
  if (previous && (previous.revision > summary.revision
    || (previous.revision === summary.revision
      && previous.source === 'inventory' && summary.source === 'directory'))) return;
  presentation.accounts = summary;
  paintBadge(presentation.oauth, summary);
}

function render(status: KimiCodeStatus | undefined): void {
  if (!status) return;
  const presentation = currentPresentation();
  if (presentation) presentation.oauth = status;
  const icon = byId('oauthKimiIcon');
  if (icon && !icon.childElementCount) icon.innerHTML = brandIconHtml('kimi', 20);
  const logout = byId<HTMLButtonElement>('oauthKimiLogoutBtn');
  const info = byId('oauthKimiInfo');
  if (status.authenticated) {
    const expiry = byId('oauthKimiExpiry');
    const label = expiryLabel(status.expire);
    if (expiry) expiry.textContent = label ? t('settings.oauthKimiExpires', {time: label})
      : t('settings.oauthConnectedAccount');
  }
  show(info, !!status.authenticated);
  show(logout, !!status.authenticated);
  paintBadge(status, presentation?.accounts);
}

async function errorText(response: Response | null): Promise<string> {
  if (!response) return 'network';
  try {
    const body = await response.json() as {error?: unknown; detail?: unknown};
    const error = body?.error;
    if (typeof error === 'string') return error;
    if (error && typeof error === 'object' && 'message' in error) return String((error as {message: unknown}).message);
    return String(body?.detail || `HTTP ${response.status}`);
  } catch { return `HTTP ${response.status}`; }
}

async function logout(ports: KimiCodePorts): Promise<void> {
  const view = captureOAuthPanel();
  if (!view) return;
  if (!await globals().showConfirm(t('settings.oauthLogoutConfirm', {provider: 'Kimi Code'}))) return;
  if (!view.isCurrent()) return;
  view.invalidateStatus();
  const response = await globals().Api.oauth.logoutPost(PROVIDER).catch(() => null);
  if (!response?.ok) {
    if (view.isCurrent()) globals().showAlert(t('settings.oauthLogoutFailed', {error: await errorText(response)}));
    return;
  }
  if (view.isCurrent()) render({status: 'not_started', authenticated: false});
  await ports.refreshCatalog(view.session);
}

export const kimiCodeLogin = {render, renderAccounts, logout};
