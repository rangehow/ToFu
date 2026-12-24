/** Settings → Subscription detail for plan-key subscriptions.
 *
 * The directory is the only source of plan identity, links and connection
 * state. Each plan detail uses the same sibling-card vertical stack as OAuth
 * subscriptions (Hero + Guide card, Accounts card, optional CLI card, Local
 * Usage card, and Companion API Credit card) so there are zero nested double
 * borders across any subscription page.
 */
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {brandIconHtml} from '../../core/model-brand-icons';
import {request} from '../../api/transport';
import type {ModelRoutingDocument} from '../../api/api-v1-model-routing.generated';
import {createOAuthAccountClient, type directory, type subscription} from '../../api/oauth-accounts.generated';
import {mountSubscriptionAccounts, unmountSubscriptionAccounts} from './oauth-accounts';
import {kimiCodeLogin} from './kimi-code-login';
import {loadModelRoutingAuthority, persistModelRoutingNow} from './model-routing-authority';
import {currentSettingsReadSession} from './panel-read-session';
import {enableProviderDisabledOfferings, toggleProviderOfferingEnabled} from './provider-model-staging';
import {summarizeProviderSupply} from './provider-settings-projection';
import {mountSubscriptionApiCredit, unmountSubscriptionApiCredit} from './subscription-api-credit';
import {mountOpencodeCliCard, prepareOpencodeDetail} from './opencode-card';
import {mountExternalCliCard} from './external-cli-card';
import {renderSubscriptionGuide, subscriptionDisplayName} from './subscription-guides';
import type {LifecycleScope} from '../../lifecycle';

interface Globals {
  _stgModelRouting?: ModelRoutingDocument | null;
  _renderModelRoutingTabs?: () => void;
}
const globals = () => featureRegistry as unknown as Globals;

/** Directory read seam; the browser uses the canonical API path. */
export interface SubscriptionPlanPorts {
  directory?(): Promise<directory>;
}

const PLAN_SORT_ORDER = [
  'glm_coding_plan',
  'bailian_token_plan',
  'bailian_coding_plan',
  'ark_coding_plan',
  'tencent_coding_plan',
  'minimax_mplan',
  'baidu_token_plan',
  'opencode_go',
  'command_code',
  'opendesign',
];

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

function externalLinkPill(href: string | undefined, label: string): HTMLAnchorElement | null {
  if (!href?.startsWith('https://')) return null;
  const anchor = document.createElement('a');
  anchor.className = 'oauth-header-link-pill';
  anchor.href = href;
  anchor.target = '_blank';
  anchor.rel = 'noopener noreferrer';
  anchor.textContent = `${label} ↗`;
  return anchor;
}

function badgeText(summary: {total: number; ready: number} | null): string {
  if (!summary || summary.total <= 0) return t('settings.oauthNotLoggedIn');
  return summary.ready === summary.total
    ? t('settings.subscriptionAccountCount', {n: summary.total})
    : t('settings.subscriptionAccountCountReady', {n: summary.total, ready: summary.ready});
}

function renderSubscriptionSupplyCard(
  host: HTMLElement,
  providerId: string,
  state: {query: string; filter: 'all' | 'disabled' | 'enabled'; feedback: string; busy: boolean},
): void {
  const doc = globals()._stgModelRouting;
  const summary = summarizeProviderSupply(doc, providerId);
  if (!summary || summary.total === 0) {
    host.hidden = true;
    host.replaceChildren();
    return;
  }
  host.hidden = false;
  host.replaceChildren();

  const head = document.createElement('div');
  head.className = 'stg-supply-head';
  const titleWrap = document.createElement('div');
  const heading = document.createElement('h4');
  heading.className = 'oauth-provider-name';
  heading.textContent = t('settings.providerSupplyTitle');
  const meta = document.createElement('div');
  meta.className = 'stg-supply-meta';
  const counts = document.createElement('span');
  counts.textContent = t('settings.providerSupplyCounts', {
    enabled: summary.enabled,
    total: summary.total,
    disabled: summary.disabled,
  });
  meta.append(counts);
  if (summary.pendingCount > 0) {
    const pendingTag = document.createElement('span');
    pendingTag.className = 'ps-dd-model-badge ps-dd-model-badge--unreg';
    pendingTag.textContent = t('settings.providerSupplyPending', {count: summary.pendingCount});
    meta.append(pendingTag);
  }
  if (state.feedback) {
    const fb = document.createElement('span');
    fb.className = 'ps-dd-model-badge ps-dd-model-badge--free';
    fb.textContent = state.feedback;
    meta.append(fb);
  }
  titleWrap.append(heading, meta);
  head.append(titleWrap);

  if (summary.enableableDisabledIds.length > 0) {
    const bulkBtn = document.createElement('button');
    bulkBtn.type = 'button';
    bulkBtn.className = 'stg-supply-bulk-btn';
    bulkBtn.disabled = state.busy;
    bulkBtn.textContent = state.busy
      ? t('settings.providerEnablingAll')
      : t('settings.providerEnableAllDisabled', {count: summary.enableableDisabledIds.length});
    bulkBtn.onclick = async () => {
      if (state.busy) return;
      state.busy = true;
      state.feedback = '';
      renderSubscriptionSupplyCard(host, providerId, state);
      const outcome = enableProviderDisabledOfferings(globals()._stgModelRouting, providerId);
      try {
        if (outcome.enabledCount > 0) {
          globals()._renderModelRoutingTabs?.();
          await persistModelRoutingNow();
          state.feedback = t('settings.providerEnabledAllDone', {count: outcome.enabledCount});
        }
      } finally {
        state.busy = false;
        renderSubscriptionSupplyCard(host, providerId, state);
      }
    };
    head.append(bulkBtn);
  }

  const toolbar = document.createElement('div');
  toolbar.className = 'stg-supply-toolbar';
  const searchInput = document.createElement('input');
  searchInput.type = 'search';
  searchInput.className = 'stg-supply-search';
  searchInput.placeholder = t('settings.providerSupplySearch');
  searchInput.value = state.query;

  const filters = document.createElement('div');
  filters.className = 'stg-supply-filters';
  const filterSpecs: ReadonlyArray<{id: 'all' | 'disabled' | 'enabled'; label: string}> = [
    {id: 'all', label: t('settings.providerSupplyFilterAll', {count: summary.total})},
    {id: 'disabled', label: t('settings.providerSupplyFilterDisabled', {count: summary.disabled})},
    {id: 'enabled', label: t('settings.providerSupplyFilterEnabled', {count: summary.enabled})},
  ];
  const list = document.createElement('div');
  list.className = 'stg-supply-list';

  const paintList = () => {
    list.replaceChildren();
    const q = state.query.trim().toLowerCase();
    const filtered = summary.rows.filter(row => {
      if (state.filter === 'disabled' && row.enabled) return false;
      if (state.filter === 'enabled' && !row.enabled) return false;
      if (!q) return true;
      const hay = [
        row.displayName, row.canonical, row.creatorName, row.creatorId,
        row.serviceTier, row.modelKind, ...row.wireIds, ...row.capabilities,
      ].join(' ').toLowerCase();
      return hay.includes(q);
    });
    if (!filtered.length) {
      const empty = document.createElement('div');
      empty.className = 'stg-supply-empty';
      empty.textContent = t('settings.providerSupplyEmpty');
      list.append(empty);
      return;
    }
    for (const row of filtered) {
      const item = document.createElement('div');
      item.className = 'stg-supply-row';
      const info = document.createElement('div');
      info.className = 'stg-supply-row-info';
      const title = document.createElement('div');
      title.className = 'stg-supply-row-title';
      const nameSpan = document.createElement('span');
      nameSpan.textContent = row.displayName;
      title.append(nameSpan);
      if (row.creatorName) {
        const creatorTag = document.createElement('span');
        creatorTag.className = 'ps-dd-model-badge';
        creatorTag.textContent = row.creatorName;
        title.append(creatorTag);
      }
      const tierBadge = document.createElement('span');
      tierBadge.className = 'ps-dd-model-badge ' + (
        row.serviceTier === 'free'
          ? 'ps-dd-model-badge--free'
          : row.serviceTier === 'subscription'
            ? 'ps-dd-model-badge--subscription'
            : 'ps-dd-model-badge--paid'
      );
      tierBadge.textContent = row.serviceTier === 'free'
        ? t('modelPicker.freeBadge')
        : row.serviceTier === 'subscription'
          ? t('modelPicker.channelSubscription')
          : t('modelPicker.paidBadge');
      title.append(tierBadge);
      if (!row.isChat) {
        const nonChat = document.createElement('span');
        nonChat.className = 'ps-dd-model-badge ps-dd-model-badge--unreg';
        nonChat.textContent = t('settings.providerSupplyNonChatTag');
        title.append(nonChat);
      }
      const sub = document.createElement('div');
      sub.className = 'stg-supply-row-sub';
      sub.textContent = row.wireIds.join(', ') || row.canonical;
      info.append(title, sub);

      const toggle = document.createElement('input');
      toggle.type = 'checkbox';
      toggle.className = 'stg-supply-toggle';
      toggle.checked = row.enabled;
      toggle.disabled = state.busy;
      toggle.setAttribute('aria-label', row.displayName);
      toggle.onchange = async () => {
        if (state.busy) return;
        state.busy = true;
        state.feedback = '';
        const changed = toggleProviderOfferingEnabled(
          globals()._stgModelRouting, providerId, row.offering.offering_id, toggle.checked,
        );
        try {
          if (changed) {
            globals()._renderModelRoutingTabs?.();
            await persistModelRoutingNow();
          }
        } finally {
          state.busy = false;
          renderSubscriptionSupplyCard(host, providerId, state);
        }
      };
      item.append(info, toggle);
      list.append(item);
    }
  };

  for (const spec of filterSpecs) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'ps-dd-filter-pill' + (state.filter === spec.id ? ' active' : '');
    btn.textContent = spec.label;
    btn.onclick = () => {
      state.filter = spec.id;
      for (const child of filters.querySelectorAll<HTMLButtonElement>('.ps-dd-filter-pill')) {
        child.classList.toggle('active', child === btn);
      }
      paintList();
    };
    filters.append(btn);
  }
  searchInput.oninput = () => {
    state.query = searchInput.value;
    paintList();
  };

  toolbar.append(searchInput, filters);
  paintList();
  host.append(head, toolbar, list);
}

function card(spec: subscription): HTMLElement {
  const root = document.createElement('section');
  root.className = 'oauth-plan-detail oauth-detail-stack';
  root.dataset.planKey = spec.provider;
  root.dataset.subscriptionBrand = spec.brand || 'generic';
  root.dataset.subscriptionMethod = 'plan_key';
  root.id = `oauthPlanDetail-${spec.provider}`;
  root.hidden = true;

  // 1. Hero & Onboarding Guide card (sibling card #1 — matches Codex/Claude/Kimi hero).
  const hero = document.createElement('div');
  hero.className = 'oauth-provider-card oauth-plan-hero';
  const header = document.createElement('div');
  header.className = 'oauth-provider-header';
  const icon = document.createElement('span');
  icon.className = 'oauth-provider-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(spec.brand || 'generic', 22);
  const name = document.createElement('h3');
  name.className = 'oauth-provider-name';
  name.tabIndex = -1;
  name.textContent = subscriptionDisplayName(spec.provider, spec.name || spec.provider);
  const method = document.createElement('span');
  method.className = 'oauth-account-method';
  method.textContent = t('settings.subscriptionAccountMethodKey');
  const badge = document.createElement('span');
  badge.className = 'oauth-status-badge' + (spec.connected ? ' authenticated' : '');
  badge.textContent = badgeText(spec.connected
    ? {total: spec.account_count, ready: spec.ready_account_count} : null);
  const actions = document.createElement('div');
  actions.className = 'oauth-provider-actions';
  for (const anchor of [
    externalLinkPill(spec.key_console_url, t('settings.subscriptionPlanGetKey')),
    externalLinkPill(spec.terms_url, t('settings.subscriptionPlanTerms')),
  ]) {
    if (anchor) actions.append(anchor);
  }
  header.append(icon, name, method, badge, actions);

  const guideHost = document.createElement('div');
  guideHost.className = 'oauth-guide-host';
  renderSubscriptionGuide(guideHost, {
    provider: spec.provider,
    connected: Boolean(spec.connected),
    consoleUrl: spec.key_console_url,
    docsUrl: spec.terms_url,
  });
  hero.append(header, guideHost);

  // 2. Accounts card (sibling card #2).
  const accounts = document.createElement('section');
  accounts.className = 'oauth-provider-card oauth-account-panel oauth-plan-accounts';
  accounts.id = `oauthPlanAccounts-${spec.provider}`;

  // 3. Authorized Model Supply Matrix sibling card.
  const supplyCard = document.createElement('section');
  supplyCard.className = 'oauth-provider-card oauth-plan-supply stg-supply-card';
  supplyCard.id = `oauthPlanSupply-${spec.provider}`;
  supplyCard.hidden = true;
  const supplyState: {query: string; filter: 'all' | 'disabled' | 'enabled'; feedback: string; busy: boolean} = {
    query: '', filter: 'all', feedback: '', busy: false,
  };

  // 4. Optional Local CLI sibling card (OpenCode & Command Code dual-mode).
  const cliHost = (spec.provider === 'opencode_go' || spec.provider === 'command_code') ? (() => {
    const el = document.createElement('section');
    el.className = 'oauth-cli-host';
    el.id = `oauthPlanCli-${spec.provider}`;
    return el;
  })() : null;

  // 5. Companion API Credit sibling card.
  const creditHost = document.createElement('section');
  creditHost.className = 'oauth-credit-host';
  creditHost.id = `oauthPlanCredit-${spec.provider}`;

  if (cliHost) root.append(hero, accounts, supplyCard, cliHost, creditHost);
  else root.append(hero, accounts, supplyCard, creditHost);
  root.dataset.accountBadge = '1';

  // The inventory is mounted on first open, never for every card in the grid.
  (root as HTMLElement & {prepareAccounts?: () => void}).prepareAccounts = () => {
    if (globals()._stgModelRouting) {
      renderSubscriptionSupplyCard(supplyCard, spec.provider, supplyState);
    } else {
      void loadModelRoutingAuthority(true).then(() => {
        if (supplyCard.isConnected) {
          renderSubscriptionSupplyCard(supplyCard, spec.provider, supplyState);
        }
      }).catch((error: unknown) => {
        console.warn('[Settings:SubscriptionPlans] model routing load failed:', error);
      });
    }
    if (cliHost) {
      if (!cliCardScopes.has(spec.provider)) {
        const session = currentSettingsReadSession();
        if (session?.isCurrent()) {
          const scope = spec.provider === 'opencode_go'
            ? mountOpencodeCliCard(cliHost, session)
            : mountExternalCliCard(cliHost, session, {
                subscription: 'command_code',
                driver: 'command_code_acp',
                title: 'Command Code (CLI)',
                brand: 'commandcode',
              });
          cliCardScopes.set(spec.provider, scope);
          scope.add(() => {
            if (cliCardScopes.get(spec.provider) === scope) cliCardScopes.delete(spec.provider);
          });
        }
      }
      if (spec.provider === 'opencode_go') prepareOpencodeDetail();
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
        renderSubscriptionGuide(guideHost, {
          provider: spec.provider,
          connected: summary.total > 0,
          consoleUrl: spec.key_console_url,
          docsUrl: spec.terms_url,
        });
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
  const sorted = [...next].sort((a, b) => {
    const connDiff = Number(Boolean(b.connected)) - Number(Boolean(a.connected));
    if (connDiff !== 0) return connDiff;
    const ia = PLAN_SORT_ORDER.indexOf(a.provider);
    const ib = PLAN_SORT_ORDER.indexOf(b.provider);
    if (ia !== -1 || ib !== -1) return (ia === -1 ? 999 : ia) - (ib === -1 ? 999 : ib);
    return (a.name || a.provider).localeCompare(b.name || b.provider);
  });
  specs = sorted;
  host.replaceChildren(...sorted.map(card));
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
