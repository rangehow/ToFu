/** Companion API Credit ("API 增金") panel mounted inside every subscription detail.
 *
 * Uses the unified `/api/v4/oauth/accounts` inventory + commands (`method: 'api_credit'`)
 * and the Rust-backed `api_credit` metadata from `/api/v4/oauth/subscriptions`.
 *
 * Supports two inventory modes to guarantee at most one `/api/v4/oauth/accounts` read
 * per detail open:
 * - `sharedInventory: true` (Codex, Kimi, plan-key cards): receives snapshots & refresh
 *   directly from the sibling primary `oauth-accounts` controller.
 * - `sharedInventory: false` (Claude, Antigravity): reads `inventory(provider)` once
 *   when the detail opens.
 */
import {ApiError, request} from '../../api/transport';
import {
  createOAuthAccountClient, type account, type apiCredit,
} from '../../api/oauth-accounts.generated';
import {featureRegistry} from '../../feature-registry';
import {t} from '../../i18n';
import {createLifecycleScope} from '../../lifecycle';
import {createButton, createDisclosureSummary, createField} from '../../ui';
import {currentSettingsReadSession} from './panel-read-session';
import {
  getSubscriptionDirectoryEntry, onSubscriptionDirectoryChange,
  updateDirectoryCreditSummary,
} from './subscription-plans';

export interface CompanionCreditSnapshot {
  revision: number;
  accounts: account[];
  refresh: () => Promise<void>;
}

export interface CompanionCreditOptions {
  provider: string;
  sharedInventory?: boolean;
}

export interface CompanionCreditHandle {
  syncSnapshot(snapshot: CompanionCreditSnapshot): void;
  destroy(): void;
}

/** Extract clean host label from an HTTP(S) base URL for compact row chips. */
export function hostFromBaseUrl(url: string | undefined): string {
  const raw = (url ?? '').trim();
  if (!raw) return '';
  try {
    const parsed = new URL(raw);
    return parsed.host || raw;
  } catch {
    return raw;
  }
}

function cleanLabel(value: string): string {
  return value.replace(/[\p{Cc}\p{Bidi_Control}]/gu, '').trim();
}

function compactKeyHint(hint: string): string {
  const clean = hint.trim();
  if (clean.length <= 20) return clean;
  return `${clean.slice(0, 8)}…${clean.slice(-6)}`;
}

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

const activeHandles = new Map<string, CompanionCreditHandle>();

export function unmountSubscriptionApiCredit(provider: string, root: HTMLElement): void {
  activeHandles.get(`${provider}:${root.id}`)?.destroy();
}

export function mountSubscriptionApiCredit(
  root: HTMLElement,
  options: CompanionCreditOptions,
): CompanionCreditHandle | null {
  const key = `${options.provider}:${root.id}`;
  activeHandles.get(key)?.destroy();
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return null;

  const doc = root.ownerDocument;
  const scope = createLifecycleScope(window);
  let destroyed = false;

  const client = createOAuthAccountClient({
    get: path => request(path, {signal: scope.signal}),
    post: (path, json) => request(path, {method: 'POST', json}),
  });

  let revision: number | null = null;
  let creditAccounts: account[] = [];
  let pending = false;
  let formMode: null | {kind: 'add'} | {kind: 'rekey'; account: account} = null;
  let renamingId: string | null = null;
  let statusMessage = '';
  let statusTone: 'neutral' | 'error' = 'neutral';
  let sharedRefresh: (() => Promise<void>) | null = null;
  let generation = 0;

  const isCurrent = () => !destroyed && session.isCurrent() && !scope.signal.aborted && root.isConnected;
  const creditSpec = (): apiCredit | null => getSubscriptionDirectoryEntry(options.provider)?.api_credit ?? null;

  const card = doc.createElement('section');
  card.className = 'oauth-credit-card';
  card.dataset.creditProvider = options.provider;
  card.setAttribute('aria-label', t('settings.subscriptionApiCreditTitle'));

  const header = doc.createElement('div');
  header.className = 'oauth-credit-header';

  const headingGroup = doc.createElement('div');
  headingGroup.className = 'oauth-credit-heading';
  const title = doc.createElement('h4');
  title.className = 'oauth-credit-title';
  title.textContent = t('settings.subscriptionApiCreditTitle');
  const presetPill = doc.createElement('span');
  presetPill.className = 'oauth-credit-preset';
  const statusPill = doc.createElement('span');
  statusPill.className = 'oauth-credit-badge';
  headingGroup.append(title, presetPill, statusPill);

  const actions = doc.createElement('div');
  actions.className = 'oauth-credit-actions';
  header.append(headingGroup, actions);

  const explainer = doc.createElement('p');
  explainer.className = 'oauth-credit-explainer';
  explainer.textContent = t('settings.subscriptionApiCreditDesc');

  const notice = doc.createElement('p');
  notice.className = 'oauth-credit-notice';
  notice.setAttribute('role', 'status');

  const formHost = doc.createElement('div');
  formHost.className = 'oauth-credit-form-host';

  const list = doc.createElement('div');
  list.className = 'oauth-credit-list';

  card.append(header, explainer, notice, formHost, list);
  root.replaceChildren(card);

  function setStatus(message: string, tone: 'neutral' | 'error' = 'neutral') {
    statusMessage = message;
    statusTone = tone;
    notice.textContent = message;
    notice.dataset.tone = tone;
  }

  async function refreshSelf(): Promise<void> {
    if (!isCurrent()) return;
    if (options.sharedInventory && sharedRefresh) {
      await sharedRefresh();
      return;
    }
    const read = ++generation;
    try {
      const next = await client.inventory(options.provider);
      if (!isCurrent() || generation !== read) return;
      applySnapshot(next.revision, next.accounts);
    } catch {
      if (!isCurrent() || generation !== read) return;
      setStatus(t('settings.authSourcesLoadFail'), 'error');
    }
  }

  function applySnapshot(nextRevision: number, allAccounts: account[]): void {
    revision = nextRevision;
    creditAccounts = allAccounts.filter(row => row.method === 'api_credit');
    const configuredUrl = creditAccounts.find(row => row.is_default && row.base_url)?.base_url
      ?? creditAccounts.find(row => row.base_url)?.base_url
      ?? '';
    updateDirectoryCreditSummary(options.provider, {
      connected: creditAccounts.length > 0,
      accountCount: creditAccounts.length,
      readyAccountCount: creditAccounts.filter(row => row.status === 'authorized').length,
      configuredBaseUrl: configuredUrl,
    });
    paint();
  }

  async function runCommand(op: () => Promise<unknown>): Promise<boolean> {
    if (pending || !isCurrent()) return false;
    if (revision === null) {
      await refreshSelf();
      if (revision === null || !isCurrent()) return false;
    }
    pending = true;
    setStatus(t('settings.channels.working'));
    paint();
    try {
      await op();
      if (!isCurrent()) return false;
      formMode = null;
      renamingId = null;
      setStatus('');
      await refreshSelf();
      notifyModelRoutingChanged();
      return true;
    } catch (error) {
      if (!isCurrent()) return false;
      if (error instanceof ApiError) {
        if (error.status === 409) {
          setStatus(t('settings.oauthAccountsConflict'), 'error');
          await refreshSelf();
          return false;
        }
        if (error.status === 400) {
          const code = String(error.code ?? '');
          const isUrlError = code.includes('base_url') || /base_url/i.test(error.message);
          setStatus(
            isUrlError
              ? t('settings.subscriptionApiCreditBadUrl')
              : t('settings.subscriptionApiCreditKeyRejected'),
            'error',
          );
          return false;
        }
      }
      setStatus(t('settings.oauthAccountCommandFailed'), 'error');
      return false;
    } finally {
      pending = false;
      if (isCurrent()) paint();
    }
  }

  function renderForm(): void {
    formHost.replaceChildren();
    if (!formMode) return;
    const spec = creditSpec();
    const replacing = formMode.kind === 'rekey' ? formMode.account : null;

    const form = doc.createElement('form');
    form.className = 'oauth-credit-form';

    const keyField = createField({
      label: t('settings.subscriptionApiCreditKeyLabel'),
      required: true,
    }, doc);
    const keyInput = keyField.control as HTMLInputElement;
    keyInput.type = 'password';
    keyInput.autocomplete = 'off';
    keyInput.spellcheck = false;
    keyInput.placeholder = t('settings.subscriptionApiCreditKeyPlaceholder');
    keyInput.disabled = pending;

    const aliasField = createField({
      label: t('settings.subscriptionAccountAliasLabel'),
      value: replacing?.alias ?? '',
    }, doc);
    const aliasInput = aliasField.control as HTMLInputElement;
    aliasInput.autocomplete = 'off';
    aliasInput.maxLength = 128;
    aliasInput.disabled = pending;
    if (replacing) aliasField.el.hidden = true;

    const defaultUrl = replacing?.base_url || spec?.configured_base_url || spec?.default_base_url || '';
    const requireUrl = Boolean(spec?.requires_custom_base_url && !defaultUrl);
    const endpointDetails = doc.createElement('details');
    endpointDetails.className = 'oauth-credit-endpoint';
    if (requireUrl) endpointDetails.open = true;

    const summary = createDisclosureSummary(doc);
    const host = hostFromBaseUrl(defaultUrl);
    summary.textContent = host
      ? `${t('settings.subscriptionApiCreditCustomEndpoint')} · ${host}`
      : t('settings.subscriptionApiCreditCustomEndpoint');

    const urlField = createField({
      label: t('settings.subscriptionApiCreditBaseUrlLabel'),
      value: defaultUrl,
      required: requireUrl,
    }, doc);
    const urlInput = urlField.control as HTMLInputElement;
    urlInput.type = 'url';
    urlInput.autocomplete = 'off';
    urlInput.spellcheck = false;
    urlInput.placeholder = spec?.default_base_url || 'https://api.example.com/v1';
    urlInput.disabled = pending;
    endpointDetails.append(summary, urlField.el);

    const buttonsRow = doc.createElement('div');
    buttonsRow.className = 'oauth-credit-form-actions';
    const submitBtn = createButton({
      label: pending ? t('settings.channels.working') : t('settings.subscriptionApiCreditSave'),
      type: 'submit',
      variant: 'primary',
      size: 'sm',
      disabled: pending,
    }, doc);
    const cancelBtn = createButton({
      label: t('settings.cancel'),
      variant: 'ghost',
      size: 'sm',
      disabled: pending,
      onClick: () => {
        formMode = null;
        setStatus('');
        paint();
      },
    }, doc);
    buttonsRow.append(submitBtn, cancelBtn);

    form.append(keyField.el, aliasField.el, endpointDetails, buttonsRow);
    form.addEventListener('submit', event => {
      event.preventDefault();
      const apiKey = keyInput.value.trim();
      const alias = cleanLabel(aliasInput.value);
      const customUrl = urlInput.value.trim();
      if (!apiKey || pending) return;
      const basePayload = customUrl && customUrl !== (spec?.default_base_url || '')
        ? {base_url: customUrl}
        : (requireUrl && customUrl ? {base_url: customUrl} : {});
      if (replacing) {
        void runCommand(() => client.command({
          action: 'reauth',
          provider: options.provider,
          method: 'api_credit',
          account_id: replacing.account_id,
          api_key: apiKey,
          expected_revision: revision!,
          ...basePayload,
        }));
      } else {
        void runCommand(() => client.command({
          action: 'add',
          provider: options.provider,
          method: 'api_credit',
          api_key: apiKey,
          expected_revision: revision!,
          ...(alias ? {alias} : {}),
          ...basePayload,
        }));
      }
    });
    form.addEventListener('keydown', event => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        formMode = null;
        setStatus('');
        paint();
      }
    });
    formHost.append(form);
    if (!pending) keyInput.focus();
  }

  function renderRow(row: account, index: number): HTMLElement {
    const el = doc.createElement('div');
    el.className = 'oauth-credit-row';
    el.dataset.creditAccountId = row.account_id;

    const main = doc.createElement('div');
    main.className = 'oauth-credit-row-main';

    const name = doc.createElement('bdi');
    name.className = 'oauth-credit-row-name';
    const displayName = cleanLabel(row.alias) || t('settings.subscriptionApiCreditKeyNumber', {n: index + 1});
    name.textContent = displayName;
    main.append(name);

    if (row.key_hint) {
      const hint = doc.createElement('code');
      hint.className = 'oauth-credit-row-code';
      hint.textContent = compactKeyHint(row.key_hint);
      hint.title = row.key_hint;
      main.append(hint);
    }

    const host = hostFromBaseUrl(row.base_url);
    if (host) {
      const hostChip = doc.createElement('span');
      hostChip.className = 'oauth-credit-row-host';
      hostChip.textContent = host;
      hostChip.title = row.base_url ?? host;
      main.append(hostChip);
    }

    if (row.is_default) {
      const def = doc.createElement('span');
      def.className = 'oauth-credit-badge oauth-credit-badge-default';
      def.textContent = t('settings.oauthAccountDefault');
      main.append(def);
    }

    const rowActions = doc.createElement('div');
    rowActions.className = 'oauth-credit-row-actions';
    if (!row.is_default && creditAccounts.length > 1) {
      rowActions.append(createButton({
        label: t('settings.oauthAccountMakeDefault'),
        size: 'sm',
        variant: 'secondary',
        disabled: pending,
        onClick: () => void runCommand(() => client.command({
          action: 'default',
          provider: options.provider,
          account_id: row.account_id,
          expected_revision: revision!,
        })),
      }, doc));
    }
    rowActions.append(createButton({
      label: t('settings.subscriptionAccountReplaceKey'),
      size: 'sm',
      variant: 'secondary',
      disabled: pending,
      onClick: () => {
        renamingId = null;
        formMode = {kind: 'rekey', account: row};
        setStatus('');
        paint();
      },
    }, doc));
    rowActions.append(createButton({
      label: t('paper.folderRename'),
      size: 'sm',
      variant: 'ghost',
      disabled: pending,
      onClick: () => {
        formMode = null;
        renamingId = renamingId === row.account_id ? null : row.account_id;
        paint();
      },
    }, doc));
    rowActions.append(createButton({
      label: t('common.remove'),
      size: 'sm',
      variant: 'danger',
      disabled: pending,
      onClick: () => {
        if (!window.confirm(t('settings.subscriptionApiCreditRemoveConfirm', {name: displayName}))) return;
        void runCommand(() => client.command({
          action: 'remove',
          provider: options.provider,
          account_id: row.account_id,
          expected_revision: revision!,
        }));
      },
    }, doc));

    el.append(main, rowActions);

    if (renamingId === row.account_id) {
      const editForm = doc.createElement('form');
      editForm.className = 'oauth-credit-rename';
      const field = createField({
        label: t('settings.oauthAccountAlias', {name: displayName}),
        value: row.alias,
        required: true,
      }, doc);
      const input = field.control as HTMLInputElement;
      input.autocomplete = 'off';
      input.maxLength = 128;
      editForm.append(
        field.el,
        createButton({label: t('settings.save'), type: 'submit', size: 'sm', variant: 'primary', disabled: pending}, doc),
        createButton({
          label: t('settings.cancel'),
          size: 'sm',
          variant: 'ghost',
          onClick: () => { renamingId = null; paint(); },
        }, doc),
      );
      editForm.addEventListener('submit', event => {
        event.preventDefault();
        const nextAlias = cleanLabel(input.value);
        if (!nextAlias || pending) return;
        void runCommand(() => client.command({
          action: 'rename',
          provider: options.provider,
          account_id: row.account_id,
          alias: nextAlias,
          expected_revision: revision!,
        }));
      });
      el.append(editForm);
      if (!pending) setTimeout(() => { input.focus(); input.select(); }, 0);
    }

    return el;
  }

  function paint(): void {
    if (!isCurrent()) return;
    const spec = creditSpec();
    presetPill.textContent = spec?.label || '';
    presetPill.hidden = !presetPill.textContent;

    const count = revision === null ? (spec?.account_count ?? 0) : creditAccounts.length;
    statusPill.className = 'oauth-credit-badge' + (count > 0 ? ' connected' : '');
    statusPill.textContent = count > 0
      ? t('settings.subscriptionApiCreditConnected', {n: count})
      : t('settings.subscriptionApiCreditNotConfigured');

    actions.replaceChildren();
    if (spec?.key_console_url?.startsWith('https://')) {
      const link = doc.createElement('a');
      link.className = 'oauth-credit-console-link';
      link.href = spec.key_console_url;
      link.target = '_blank';
      link.rel = 'noopener noreferrer';
      link.textContent = t('settings.subscriptionPlanGetKey') + ' ↗';
      actions.append(link);
    }
    const addBtn = createButton({
      label: t('settings.subscriptionApiCreditAdd'),
      size: 'sm',
      variant: count > 0 ? 'secondary' : 'primary',
      disabled: pending,
      onClick: () => {
        renamingId = null;
        formMode = formMode?.kind === 'add' ? null : {kind: 'add'};
        setStatus('');
        paint();
      },
    }, doc);
    addBtn.classList.add('oauth-credit-add-btn');
    actions.append(addBtn);

    notice.textContent = statusMessage;
    notice.dataset.tone = statusTone;
    renderForm();

    list.replaceChildren(...creditAccounts.map((row, index) => renderRow(row, index)));
    list.hidden = creditAccounts.length === 0;
  }

  const unsubDir = onSubscriptionDirectoryChange(() => paint());
  scope.add(unsubDir);

  const destroy = () => {
    if (destroyed) return;
    destroyed = true;
    scope.destroy();
    activeHandles.delete(key);
    root.replaceChildren();
  };
  session.scope.signal.addEventListener('abort', destroy, {once: true});
  scope.add(() => session.scope.signal.removeEventListener('abort', destroy));

  const handle: CompanionCreditHandle = {
    syncSnapshot(snapshot) {
      sharedRefresh = snapshot.refresh;
      applySnapshot(snapshot.revision, snapshot.accounts);
    },
    destroy,
  };
  activeHandles.set(key, handle);

  paint();
  if (!options.sharedInventory) {
    void refreshSelf();
  }
  return handle;
}
