/** Subscription account Settings controller. The generated client owns wire paths. */
import {ApiError, request} from '../../api/transport';
import {
  createOAuthAccountClient, type account, type flow,
} from '../../api/oauth-accounts.generated';
import {t} from '../../i18n';
import {subscriptionUsage} from './subscription-usage';
import {createLifecycleScope} from '../../lifecycle';
import {currentSettingsReadSession} from './panel-read-session';
import {kimiCodeLogin} from './kimi-code-login';
import {
  createSubscriptionAccountView, type AccountCopyKey, type AccountQuota,
  type AccountTextParams,
} from './oauth-account-view';
import {runAccountFlow} from './oauth-account-flow';
import {mountSubscriptionApiCredit, unmountSubscriptionApiCredit} from './subscription-api-credit';

function copy(key: AccountCopyKey, params?: AccountTextParams): string {
  if (key === 'number') return t('settings.oauthAccountNumber', {n: params?.n ?? 0});
  if (key === 'alias') return t('settings.oauthAccountAlias', {name: params?.name ?? ''});
  if (key === 'usage') return t('settings.oauthAccountUsage', {requests: params?.requests ?? 0, tokens: params?.tokenText ?? params?.tokens ?? 0});
  if (key === 'usageWithCost') return t('settings.oauthAccountUsageCost', {requests: params?.requests ?? 0, tokens: params?.tokenText ?? params?.tokens ?? 0, cost: params?.cost ?? '0'});
  if (key === 'lastUsed') return t('settings.oauthAccountLastUsed', {time: params?.time ?? ''});
  if (key === 'unknownUsage') return t('settings.oauthAccountUnknownUsage', {requests: params?.requests ?? 0, tokens: params?.tokenText ?? params?.tokens ?? 0});
  if (key === 'usageWindow') return t('settings.oauthAccountsUsageWindow', {from: params?.from ?? '', to: params?.to ?? ''});
  if (key === 'expires') return t('settings.subscriptionAccountExpires', {time: params?.time ?? ''});
  if (key === 'resetsAt') return t('settings.oauthQuotaResetsAt', {time: params?.time ?? ''});
  if (key === 'accountDetails') return t('settings.subscriptionAccountDetails', {n: params?.n ?? 0, tokens: params?.tokenText ?? '0', used: params?.used ?? 0});
  if (key === 'accountDetailsNoQuota') return t('settings.subscriptionAccountDetailsNoQuota', {n: params?.n ?? 0, tokens: params?.tokenText ?? '0'});
  if (key === 'accountDetailsReading') return t('settings.subscriptionAccountDetailsReading', {n: params?.n ?? 0, tokens: params?.tokenText ?? '0'});
  if (key === 'keyLabel') return t('settings.subscriptionAccountKeyLabel');
  if (key === 'keyPlaceholder') return t('settings.subscriptionAccountKeyPlaceholder');
  if (key === 'aliasPlaceholder') return t('settings.subscriptionAccountAliasLabel');
  if (key === 'connect') return t('settings.subscriptionAccountConnect');
  if (key === 'replaceKey') return t('settings.subscriptionAccountReplaceKey');
  if (key === 'keyRejected') return t('settings.subscriptionAccountKeyRejected');
  if (key === 'methodOauth') return t('settings.subscriptionAccountMethodOauth');
  if (key === 'methodKey') return t('settings.subscriptionAccountMethodKey');
  if (key === 'quotaHeading') return t('settings.subscriptionAccountQuota');
  if (key === 'quotaRemaining') return t('settings.oauthQuotaRemaining', {remaining: params?.remaining ?? 0});
  if (key === 'quotaReasonNotConnected') return t('settings.oauthQuotaReasonNotConnected');
  if (key === 'quotaReasonUnauthorized') return t('settings.oauthQuotaReasonUnauthorized');
  if (key === 'quotaReasonAccountCredential') return t('settings.oauthQuotaReasonAccountCredential');
  if (key === 'quotaReasonNetwork') return t('settings.oauthQuotaReasonNetwork');
  if (key === 'quotaReasonTimeout') return t('settings.oauthQuotaReasonTimeout');
  if (key === 'quotaReasonReadFailed') return t('settings.oauthQuotaReasonReadFailed');
  if (key === 'quotaReasonNotIntegrated') return t('settings.oauthQuotaReasonNotIntegrated');
  if (key === 'quotaReasonCliUsageOnly') return t('settings.oauthQuotaReasonCliUsageOnly');
  if (key === 'quotaReasonOther') return t('settings.oauthQuotaReasonOther', {reason: params?.reason ?? ''});
  if (key === 'keyShort') return t('settings.subscriptionAccountKeyShort');
  if (key === 'window5h') return t('quota.window5h');
  if (key === 'window7d') return t('quota.window7d');
  if (key === 'window30d') return t('quota.windowDays', {n: 30});
  const keys = {
    heading: 'settings.subscriptionAccountsHeading', add: 'settings.subscriptionAccountsAdd',
    empty: 'settings.subscriptionAccountsEmpty',
    default: 'settings.oauthAccountDefault', makeDefault: 'settings.oauthAccountMakeDefault',
    noneSelected: 'settings.oauthAccountNoneSelected', quotaUnavailable: 'settings.oauthAccountQuotaUnknown',
    cancel: 'settings.cancel', remove: 'common.remove', rename: 'paper.folderRename', save: 'settings.save',
    expired: 'err.k.oauth_reauth.chip', disabled: 'settings.oauthAccountDisabled',
    relogin: 'settings.oauthAccountsRelogin', refresh: 'ri.refresh',
    ready: 'settings.oauthAccountAuthorized', unknown: 'ri.statusUnknown', working: 'settings.channels.working',
    error: 'settings.oauthError', waitingAuth: 'settings.oauthWaitingAuth', loading: 'common.loading',
    actionFailed: 'settings.oauthAccountCommandFailed', loadFailed: 'settings.authSourcesLoadFail',
    usageNote: 'settings.oauthAccountsUsageNote', usageWindow: 'settings.oauthAccountsUsageWindow',
    usageUnavailable: 'settings.oauthAccountsUsageUnavailable',
  } as const;
  return t(keys[key]);
}

type WriteFields =
  | {action: 'rename'; account_id: string; alias: string}
  | {action: 'default'; account_id: string}
  | {action: 'remove'; account_id: string};

export interface SubscriptionAccountOptions {
  provider: string;
  method: 'oauth' | 'api_key';
  multiAccount: boolean;
  /** False for a subscription whose only sign-in is the legacy hero card. */
  manage: boolean;
  /** Optional heading override (e.g. Kimi Code plan keys inside unified Kimi card). */
  headingOverride?: string;
  onInventory?(summary: {total: number; ready: number;
    defaultId: string | null; revision: number}): void;
  /** Full inventory snapshot for sibling companion API-credit presenter (single GET). */
  onInventorySnapshot?(snapshot: {revision: number; accounts: account[]; refresh: () => Promise<void>}): void;
}

const mounted = new Map<string, () => void>();

/** Mount one provider's account inventory into a disposable detail root. */
export function mountSubscriptionAccounts(
  root: HTMLElement, options: SubscriptionAccountOptions,
): void {
  const key = `${options.provider}:${root.id}`;
  mounted.get(key)?.();
  if (!options.manage) return;
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return;
  const scope = createLifecycleScope(window);
  const close = () => {
    scope.destroy();
    mounted.delete(key);
    root.replaceChildren();
  };
  session.scope.signal.addEventListener('abort', close, {once: true});
  mounted.set(key, close);
  scope.add(() => session.scope.signal.removeEventListener('abort', close));

  const isCurrent = () => session.isCurrent() && !scope.signal.aborted && root.isConnected;
  const client = createOAuthAccountClient({
    get: path => request(path, {signal: scope.signal}),
    post: (path, json) => request(path, {method: 'POST', json}),
  });
  const list = document.createElement('div'), flowRoot = document.createElement('div');
  const notice = document.createElement('p');
  notice.className = 'oauth-account-notice';
  notice.setAttribute('role', 'status');
  root.setAttribute('aria-label', options.headingOverride ?? t('settings.subscriptionAccountsHeading'));
  root.append(list, notice, flowRoot);
  let revision: number | null = null;
  let generation = 0;
  let inventory: Awaited<ReturnType<typeof client.inventory>> | null = null;

  function primaryAccountsOf(rows: account[]): account[] {
    return rows.filter(row => row.method !== 'api_credit');
  }

  function paint(): void {
    if (!isCurrent() || !inventory) return;
    const reading = subscriptionUsage.quotaReading(options.provider);
    const quotas = (reading.quota?.accounts ?? {}) as Record<string, AccountQuota>;
    const providerQuota = reading.quota?.status === 'ok' && reading.quota.windows?.length
      ? (reading.quota as unknown as AccountQuota)
      : undefined;
    const primary = primaryAccountsOf(inventory.accounts);
    view.present({
      provider: options.provider,
      selectedId: inventory.default_account_id,
      usage: inventory.usage ?? null,
      quotas,
      quotaState: {phase: reading.phase, reason: reading.reason},
      accounts: primary.map(row => ({
        id: row.account_id, alias: row.alias,
        status: row.status === 'authorized' ? 'ready'
          : row.status === 'needs_reauth' ? 'expired'
          : row.status === 'disabled' ? 'disabled' : 'unknown',
        method: row.method as 'oauth' | 'api_key' | 'local_cli',
        credentialId: row.credential_id,
        isDefault: row.is_default, keyHint: row.key_hint,
        expiresAt: row.expires_at,
        usage: inventory!.usage?.accounts?.[row.account_id],
        quota: quotas[row.account_id] ?? (primary.length === 1 ? providerQuota : undefined),
      })),
    });
  }

  async function refresh(forceQuota = false) {
    if (!isCurrent()) return;
    // The provider-meter read is shared with the value section: one per
    // opening, never one per account or detail. The inventory below paints
    // from the local projection without waiting for it.
    void subscriptionUsage.ensureQuotas(forceQuota);
    const read = ++generation;
    try {
      const next = await client.inventory(options.provider);
      if (!isCurrent() || generation !== read) return;
      revision = next.revision;
      inventory = next;
      paint();
      const primary = primaryAccountsOf(next.accounts);
      options.onInventory?.({
        total: primary.length,
        ready: primary.filter(row => row.status === 'authorized').length,
        defaultId: next.default_account_id,
        revision: next.revision,
      });
      options.onInventorySnapshot?.({
        revision: next.revision,
        accounts: next.accounts,
        refresh: () => refresh(false),
      });
    } catch {
      if (!isCurrent() || generation !== read) return;
      revision = null;
      inventory = null;
      view.present(null, true);
    }
  }

  async function command<T>(operation: () => Promise<T>, context: 'account' | 'sign-in' = 'account'): Promise<T | false> {
    if (!isCurrent() || revision === null) return false;
    notice.textContent = '';
    try { return await operation(); }
    catch (error) {
      if (error instanceof ApiError && (error.status === 409 || error.status === 404) && isCurrent()) {
        notice.textContent = t(error.status === 409 ? 'settings.oauthAccountsConflict'
          : context === 'sign-in' ? 'settings.oauthAccountSignInUnavailable' : 'settings.oauthAccountCommandFailed');
        await refresh();
        return false;
      }
      if (error instanceof ApiError && error.status === 400 && context === 'account' && isCurrent()) {
        notice.textContent = t('settings.subscriptionAccountKeyRejected');
        await refresh();
        return false;
      }
      throw error;
    }
  }

  async function write(fields: WriteFields): Promise<void | false> {
    const expected_revision = revision!;
    const result = await command(() => client.command({provider: options.provider, expected_revision, ...fields}));
    if (result === false) return false;
    if (!('revision' in result)) throw new Error('Missing account acknowledgement');
  }

  async function addKey(apiKey: string, alias: string): Promise<void | false> {
    const expected_revision = revision!;
    const result = await command(() => client.command({
      action: 'add', provider: options.provider, method: 'api_key', api_key: apiKey,
      expected_revision, ...(alias ? {alias} : {}),
    }));
    if (result === false) return false;
  }

  async function rekey(id: string, apiKey: string): Promise<void | false> {
    const expected_revision = revision!;
    const result = await command(() => client.command({
      action: 'reauth', provider: options.provider, method: 'api_key',
      account_id: id, api_key: apiKey, expected_revision,
    }));
    if (result === false) return false;
  }

  async function login(id?: string, alias?: string): Promise<void | false> {
    const expected_revision = revision!;
    const result = await command(() => runAccountFlow(flowRoot, id ? `${copy('relogin')}: ${alias}` : copy('add'), {
      scope,
      async start(method) {
        if (!isCurrent()) throw new Error('Retired subscription settings');
        const base = {provider: options.provider, expected_revision, method};
        const result = await client.command(id
          ? {...base, action: 'reauth', account_id: id}
          : {...base, action: 'add'});
        if (!('flow_id' in result) || (id && result.account_id !== id)) throw new Error('Wrong authorization target');
        return result;
      },
      async complete(flow_id, callback): Promise<flow> {
        if (!isCurrent()) throw new Error('Retired subscription settings');
        const base = {provider: options.provider, flow_id};
        try {
          const result = await client.command(callback ? {...base, action: 'complete', ...callback} : {...base, action: 'poll'});
          if (!('flow_id' in result)) throw new Error('Missing flow acknowledgement');
          return result;
        } catch (error) {
          // A lost response can follow a committed exchange. Read the exact flow,
          // never repeat the write and never infer success from singleton status.
          if (!(error instanceof ApiError) || (error.status !== 0 && error.status < 500) || !isCurrent()) throw error;
          const observed = await client.flow(flow_id);
          if (observed.status !== 'authorized') throw error;
          return observed;
        }
      },
    }), 'sign-in');
    if (result === false) return false;
  }

  const view = createSubscriptionAccountView(list, {
    text: (k, params) => (k === 'heading' && options.headingOverride ? options.headingOverride : copy(k, params)),
    isCurrent, refresh,
    multiAccount: options.multiAccount,
    addOauth: options.method === 'oauth' ? () => login() : undefined,
    addKey: options.method === 'api_key' ? addKey : undefined,
    rekey: options.method === 'api_key' ? rekey : undefined,
    relogin: login,
    rename: (account_id, alias) => write({action: 'rename', account_id, alias}),
    remove: account_id => write({action: 'remove', account_id}),
    select: account_id => write({action: 'default', account_id}),
    confirmRemove: async alias => isCurrent() && window.confirm(t('settings.oauthAccountRemoveConfirm', {name: alias})),
  });
  const unsubscribeQuota = subscriptionUsage.onQuotaChange(paint);
  scope.add(() => { unsubscribeQuota(); });
  void refresh();
}

export function unmountSubscriptionAccounts(provider: string, root: HTMLElement): void {
  mounted.get(`${provider}:${root.id}`)?.();
}

export function setCodexAccountDetailActive(active: boolean): void {
  const session = currentSettingsReadSession();
  const root = document.getElementById('oauthCodexAccounts');
  const creditRoot = document.getElementById('oauthCodexCredit');
  if (!session?.isCurrent() || !root) return;
  if (!active) {
    mounted.get('codex:oauthCodexAccounts')?.();
    if (creditRoot) unmountSubscriptionApiCredit('codex', creditRoot);
    return;
  }
  const creditHandle = creditRoot
    ? mountSubscriptionApiCredit(creditRoot, {provider: 'codex', sharedInventory: true})
    : null;
  mountSubscriptionAccounts(root, {
    provider: 'codex', method: 'oauth',
    multiAccount: true, manage: true,
    onInventorySnapshot(snapshot) {
      creditHandle?.syncSnapshot(snapshot);
    },
  });
}

export function setKimiAccountDetailActive(active: boolean): void {
  const session = currentSettingsReadSession();
  const root = document.getElementById('oauthKimiPlanAccounts');
  const creditRoot = document.getElementById('oauthKimiCredit');
  if (!session?.isCurrent() || !root) return;
  if (!active) {
    mounted.get('kimi:oauthKimiPlanAccounts')?.();
    if (creditRoot) unmountSubscriptionApiCredit('kimi', creditRoot);
    return;
  }
  const creditHandle = creditRoot
    ? mountSubscriptionApiCredit(creditRoot, {provider: 'kimi', sharedInventory: true})
    : null;
  mountSubscriptionAccounts(root, {
    provider: 'kimi', method: 'api_key',
    multiAccount: true, manage: true,
    headingOverride: t('settings.subscriptionAccountMethodKey'),
    onInventory({revision, total, ready}) {
      kimiCodeLogin.renderAccounts({revision, total, ready, source: 'inventory'});
    },
    onInventorySnapshot(snapshot) {
      creditHandle?.syncSnapshot(snapshot);
    },
  });
}