/** Settings → Subscription detail for plan-key subscriptions.
 *
 * The directory is the only source of plan identity, links and connection
 * state. A plan card owns one generic account inventory: every account is an
 * independent plan key, and removing the last one disconnects the provider.
 */
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {brandIconHtml} from '../../core/model-brand-icons';
import {request} from '../../api/transport';
import {createOAuthAccountClient, type directory, type subscription} from '../../api/oauth-accounts.generated';
import {mountSubscriptionAccounts, unmountSubscriptionAccounts} from './oauth-accounts';
import {kimiCodeLogin} from './kimi-code-login';
import {currentSettingsReadSession} from './panel-read-session';
import {mountSubscriptionApiCredit, unmountSubscriptionApiCredit} from './subscription-api-credit';
import {mountOpencodeCliCard, prepareOpencodeDetail} from './opencode-card';
import type {LifecycleScope} from '../../lifecycle';

interface Globals {
  _stgModelRouting?: {providers: Array<{provider_id: string}>; provider_accesses: Array<{provider_id: string; provider_access_id: string}>; offerings: Array<{provider_access_id: string; identity_state?: string; model?: {creator_id: string; model_id: string}}>};
}
const globals = () => featureRegistry as unknown as Globals;

/** Directory read seam; the browser uses the canonical API path. */
export interface SubscriptionPlanPorts {
  directory?(): Promise<directory>;
}

let generation = 0;
let specs: subscription[] = [];
const directoryByProvider = new Map<string, subscription>();
const directoryListeners = new Set<() => void>();
const cliCardScopes = new Map<string, LifecycleScope>();
let ports: SubscriptionPlanPorts | null = null;

function notifyDirectory(): void {
  for (const listener of [...directoryListeners]) {
    try { listener(); } catch { /* ignore subscriber error */ }
  }
}

export function getSubscriptionDirectoryEntry(provider: string): subscription | null {
  return directoryByProvider.get(provider) ?? null;
}

export function onSubscriptionDirectoryChange(listener: () => void): () => void {
  directoryListeners.add(listener);
  return () => { directoryListeners.delete(listener); };
}

export function updateDirectoryCreditSummary(
  provider: string,
  update: {connected: boolean; accountCount: number; readyAccountCount: number; configuredBaseUrl: string},
): void {
  const existing = directoryByProvider.get(provider);
  if (!existing) return;
  const nextCredit = existing.api_credit
    ? {
        ...existing.api_credit,
        connected: update.connected,
        account_count: update.accountCount,
        ready_account_count: update.readyAccountCount,
        configured_base_url: update.configuredBaseUrl,
      }
    : undefined;
  directoryByProvider.set(provider, {
    ...existing,
    connected: existing.account_count > 0 || update.connected,
    ...(nextCredit ? {api_credit: nextCredit} : {}),
  });
  notifyDirectory();
}

function container(): HTMLElement | null { return document.getElementById('oauthPlanKeyCards'); }

/** Identified Models, the same projection as the provider card badge. */
export function connectedModels(key: string): number | null {
  const routing = globals()._stgModelRouting;
  if (!routing?.providers.some(row => row.provider_id === key)) return null;
  const accesses = new Set(routing.provider_accesses.filter(row => row.provider_id === key)
    .map(row => row.provider_access_id));
  return new Set(routing.offerings.filter(row => accesses.has(row.provider_access_id)
      && row.identity_state === 'confirmed' && !!row.model)
    .map(row => `${row.model!.creator_id}::${row.model!.model_id}`)).size;
}

function link(href: string | undefined, label: string): HTMLAnchorElement | null {
  if (!href?.startsWith('https://')) return null;
  const anchor = document.createElement('a');
  anchor.href = href;
  anchor.target = '_blank';
  anchor.rel = 'noopener noreferrer';
  anchor.textContent = label;
  return anchor;
}

function badgeText(summary: {total: number; ready: number} | null): string {
  if (!summary || summary.total <= 0) return t('settings.oauthNotLoggedIn');
  return summary.ready === summary.total
    ? t('settings.subscriptionAccountCount', {n: summary.total})
    : t('settings.subscriptionAccountCountReady', {n: summary.total, ready: summary.ready});
}

function card(spec: subscription): HTMLElement {
  const root = document.createElement('div');
  root.className = 'oauth-provider-card oauth-plan-detail';
  root.dataset.planKey = spec.provider;
  root.dataset.subscriptionBrand = spec.brand || 'generic';
  root.dataset.subscriptionMethod = 'plan_key';
  root.id = `oauthPlanDetail-${spec.provider}`;
  root.hidden = true;
  const header = document.createElement('div');
  header.className = 'oauth-provider-header';
  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(spec.brand || 'generic', 22);
  const name = document.createElement('h3');
  name.className = 'oauth-provider-name';
  name.tabIndex = -1;
  name.textContent = spec.name || spec.provider;
  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  method.textContent = t('settings.subscriptionAccountMethodKey');
  const badge = document.createElement('span');
  badge.className = 'oauth-status-badge' + (spec.connected ? ' authenticated' : '');
  badge.textContent = badgeText(spec.connected
    ? {total: spec.account_count, ready: spec.ready_account_count} : null);
  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';
  header.append(icon, name, method, badge, actions);

  const links = document.createElement('p');
  links.className = 'oauth-provider-desc';
  for (const anchor of [link(spec.key_console_url, t('settings.subscriptionPlanGetKey')),
    link(spec.terms_url, t('settings.subscriptionPlanTerms'))]) {
    if (anchor) links.append(anchor, document.createTextNode(' '));
  }
  root.append(header, links);

  const accounts = document.createElement('div');
  accounts.className = 'oauth-plan-accounts';
  accounts.id = `oauthPlanAccounts-${spec.provider}`;
  const cliHost = spec.provider === 'opencode_go' ? (() => {
    const el = document.createElement('section');
    el.className = 'oauth-cli-host';
    el.id = `oauthPlanCli-${spec.provider}`;
    return el;
  })() : null;
  const creditHost = document.createElement('div');
  creditHost.className = 'oauth-credit-host';
  creditHost.id = `oauthPlanCredit-${spec.provider}`;
  if (cliHost) root.append(accounts, cliHost, creditHost);
  else root.append(accounts, creditHost);
  root.dataset.accountBadge = '1';
  // The inventory is mounted on first open, never for every card in the grid.
  (root as HTMLElement & {prepareAccounts?: () => void}).prepareAccounts = () => {
    if (cliHost) {
      if (!cliCardScopes.has(spec.provider)) {
        const session = currentSettingsReadSession();
        if (session?.isCurrent()) {
          const scope = mountOpencodeCliCard(cliHost, session);
          cliCardScopes.set(spec.provider, scope);
          scope.add(() => {
            if (cliCardScopes.get(spec.provider) === scope) cliCardScopes.delete(spec.provider);
          });
        }
      }
      prepareOpencodeDetail();
    }
    if (accounts.dataset.mounted === '1') return;
    accounts.dataset.mounted = '1';
    const creditHandle = mountSubscriptionApiCredit(creditHost, {
      provider: spec.provider,
      sharedInventory: true,
    });
    mountSubscriptionAccounts(accounts, {
      provider: spec.provider, method: 'api_key', multiAccount: true, manage: true,
      onInventory(summary) {
        badge.textContent = badgeText({total: summary.total, ready: summary.ready});
        badge.className = 'oauth-status-badge'
          + (summary.ready ? ' authenticated' : summary.total ? ' error' : '');
        root.dataset.accountCount = String(summary.total);
      },
      onInventorySnapshot(snapshot) {
        creditHandle?.syncSnapshot(snapshot);
      },
    });
  };
  return root;
}

export function preparePlanDetail(card: HTMLElement): void {
  (card as HTMLElement & {prepareAccounts?: () => void}).prepareAccounts?.();
}

function render(next: subscription[]): void {
  const host = container();
  if (!host) return;
  for (const existing of host.querySelectorAll<HTMLElement>('[data-plan-key]')) {
    const provider = existing.dataset.planKey || '';
    const accounts = existing.querySelector<HTMLElement>('.oauth-plan-accounts');
    if (accounts) unmountSubscriptionAccounts(provider, accounts);
    const creditHost = existing.querySelector<HTMLElement>('.oauth-credit-host');
    if (creditHost) unmountSubscriptionApiCredit(provider, creditHost);
    cliCardScopes.get(provider)?.destroy();
    cliCardScopes.delete(provider);
  }
  specs = next;
  host.replaceChildren(...next.map(card));
}

async function refresh(next?: SubscriptionPlanPorts): Promise<void> {
  if (next) ports = next;
  const session = currentSettingsReadSession();
  const epoch = ++generation;
  if (!container()) return;
  const feedback = document.getElementById('oauthPlanFeedback');
  if (feedback && !specs.length) feedback.textContent = t('settings.loadingConfig');
  try {
    const data = ports?.directory
      ? await ports.directory()
      : await createOAuthAccountClient({
          get: path => request(path),
          post: (path, body) => request(path, {method: 'POST', json: body}),
        }).directory();
    if (epoch !== generation) return;
    const all = data.subscriptions || [];
    directoryByProvider.clear();
    for (const row of all) directoryByProvider.set(row.provider, row);
    const kimi = directoryByProvider.get('kimi');
    if (session?.isCurrent() && kimi) {
      kimiCodeLogin.renderAccounts({
        revision: data.revision,
        total: kimi.account_count,
        ready: kimi.ready_account_count,
        source: 'directory',
      });
    }
    render(all.filter(row => row.method === 'plan_key'));
    notifyDirectory();
    const summary = document.getElementById('oauthDirectorySummary');
    if (summary) {
      const connected = all.filter(row => row.connected).length;
      const accounts = all.reduce((total, row) => total + row.account_count, 0);
      summary.textContent = connected
        ? t('settings.subscriptionDirectorySummary', {connected, accounts}) : '';
    }
    if (feedback) feedback.textContent = '';
  } catch (error) {
    if (epoch === generation && feedback) feedback.textContent = t('settings.loadingFailed');
    console.warn('[Settings] subscription directory unavailable', error);
  }
}

function close(): void {
  generation++;
  specs = [];
  directoryByProvider.clear();
  ports = null;
  const host = container();
  if (host) {
    for (const existing of host.querySelectorAll<HTMLElement>('[data-plan-key]')) {
      const provider = existing.dataset.planKey || '';
      const accounts = existing.querySelector<HTMLElement>('.oauth-plan-accounts');
      if (accounts) unmountSubscriptionAccounts(provider, accounts);
      const creditHost = existing.querySelector<HTMLElement>('.oauth-credit-host');
      if (creditHost) unmountSubscriptionApiCredit(provider, creditHost);
      cliCardScopes.get(provider)?.destroy();
      cliCardScopes.delete(provider);
    }
  }
  host?.replaceChildren();
}

export const subscriptionPlans = {refresh, close};
featureRegistry._destroySubscriptionPlans = subscriptionPlans.close;