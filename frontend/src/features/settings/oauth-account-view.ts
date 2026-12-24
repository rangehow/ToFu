/** Subscription account inventory presentation. Provider adapters own wire fields. */
import {safeLocaleDateTime} from '../../core/format';
import {createButton, createDisclosureSummary, createField} from '../../ui';
import {quotaReasonCopy, type QuotaReasonCopy} from './quota-reason';

export interface AccountUsageBucket {
  requests: number;
  tokens: number;
  costUsd: number;
  pricedRequests: number;
  firstUsedAtMs: number | null;
  lastUsedAtMs: number | null;
}
export interface AccountUsageSummary {
  source: 'local_record';
  provider: string;
  status?: 'unavailable';
  accounts?: Record<string, AccountUsageBucket>;
  unknown?: AccountUsageBucket;
  window?: {fromMs: number; toMs: number} | null;
  truncated?: boolean;
}
export interface AccountQuotaWindow {
  name: string;
  used_percent: number;
  remaining_percent: number;
  resets_at?: number | null;
  status?: string;
}
export interface AccountQuota {
  source: 'provider_api';
  status: 'ok' | 'unavailable';
  reason?: string;
  captured_at?: number;
  windows?: AccountQuotaWindow[];
}
export interface SubscriptionAccount {
  id: string;
  alias: string;
  status: 'ready' | 'expired' | 'disabled' | 'unknown';
  method: 'oauth' | 'api_key' | 'local_cli';
  credentialId: string;
  isDefault: boolean;
  keyHint: string;
  expiresAt: number;
  usage?: AccountUsageBucket;
  quota?: AccountQuota;
}
export interface SubscriptionAccounts {
  provider: string;
  accounts: readonly SubscriptionAccount[];
  selectedId: string | null;
  usage?: AccountUsageSummary | null;
  quotas?: Record<string, AccountQuota>;
  /** The shared provider-meter read; loading and failure stay distinct. */
  quotaState?: {phase: 'idle' | 'loading' | 'ready' | 'failed'; reason?: string};
}
export type AccountCopyKey =
  QuotaReasonCopy
  | 'cancel' | 'actionFailed' | 'add' | 'alias' | 'default'
  | 'expired' | 'disabled' | 'loadFailed' | 'loading' | 'makeDefault' | 'noneSelected'
  | 'number' | 'quotaUnavailable' | 'ready' | 'refresh' | 'relogin'
  | 'remove' | 'rename' | 'unknown' | 'working' | 'heading'
  | 'error' | 'waitingAuth' | 'save' | 'empty'
  | 'usageNote' | 'usageWindow' | 'usageUnavailable' | 'usage'
  | 'usageWithCost' | 'lastUsed' | 'unknownUsage' | 'accountDetailsReading'
  | 'keyLabel' | 'keyPlaceholder' | 'aliasPlaceholder'
  | 'connect' | 'replaceKey' | 'keyRejected' | 'methodOauth' | 'methodKey'
  | 'expires' | 'resetsAt' | 'quotaHeading' | 'quotaRemaining' | 'keyShort'
  | 'window5h' | 'window7d' | 'window30d'
  | 'accountDetails' | 'accountDetailsNoQuota';

export interface AccountTextParams {
  n?: number;
  name?: string;
  requests?: number;
  tokens?: number;
  cost?: string;
  from?: string;
  to?: string;
  time?: string;
  remaining?: number;
  tokenText?: string;
  used?: number;
  reason?: string;
}

export interface SubscriptionAccountActions {
  text(key: AccountCopyKey, params?: AccountTextParams): string;
  isCurrent(): boolean;
  refresh(forceQuota?: boolean): void | Promise<void>;
  multiAccount: boolean;
  /** OAuth browser/device sign-in. */
  addOauth?(): Promise<void | false>;
  relogin?(id: string, alias: string): Promise<void | false>;
  /** Plan-key account creation; returns false when the key is rejected. */
  addKey?(apiKey: string, alias: string): Promise<void | false>;
  rekey?(id: string, apiKey: string): Promise<void | false>;
  rename?(id: string, alias: string): Promise<void | false>;
  remove?(id: string): Promise<void | false>;
  select?(id: string): Promise<void | false>;
  /** The host must present the alias as plain text and await human approval. */
  confirmRemove(alias: string): Promise<boolean>;
}

function label(alias: string): string {
  // Keep names single-directionally isolated by the caller's <bdi>; strip
  // explicit bidi controls and other non-printing control characters.
  return alias.replace(/[\p{Cc}\p{Bidi_Control}]/gu, '').trim();
}

const statuses = {
  ready: 'ready', expired: 'expired', disabled: 'disabled',
  unknown: 'unknown',
} as const;
const tones = {ready: 'authenticated', expired: 'error', disabled: 'pending',
  unknown: ''};

function count(value: number): string {
  return new Intl.NumberFormat().format(Math.max(0, Math.trunc(value)));
}

function money(value: number): string {
  return value.toFixed(4);
}

function moment(ms: number | null | undefined): string {
  return typeof ms === 'number' && Number.isFinite(ms) ? new Date(ms).toLocaleString() : '';
}

function compactTokens(value: number): string {
  return new Intl.NumberFormat(undefined, {notation: 'compact', maximumFractionDigits: 1})
    .format(Math.max(0, value));
}

function compactKeyHint(hint: string): string {
  const clean = hint.trim();
  if (clean.length <= 20) return clean;
  return `${clean.slice(0, 8)}…${clean.slice(-6)}`;
}

function quotaFillTone(remaining: number): string {
  if (remaining < 20) return 'is-low';
  if (remaining < 50) return 'is-caution';
  return 'is-healthy';
}

/** The tightest account reading in the longest reported window. */
function quotaUsed(quota: AccountQuota | undefined): number | null {
  if (!quota || quota.status !== 'ok' || !quota.windows?.length) return null;
  const byWindow = new Map<string, number>();
  for (const meter of quota.windows) {
    const used = Number(meter.used_percent);
    if (!Number.isFinite(used)) continue;
    byWindow.set(meter.name, Math.max(byWindow.get(meter.name) ?? 0, used));
  }
  if (!byWindow.size) return null;
  const name = ['monthly', 'weekly', 'rolling'].find(key => byWindow.has(key))
    ?? [...byWindow.keys()][0];
  return Math.max(0, Math.min(100, byWindow.get(name)!));
}

function resetLabel(seconds: number | null | undefined, textFor: SubscriptionAccountActions['text']): string {
  if (typeof seconds !== 'number' || !Number.isFinite(seconds) || seconds <= 0) return '';
  const time = safeLocaleDateTime(seconds * 1000, '',
    document.documentElement.lang || undefined,
    {month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit'});
  return time ? textFor('resetsAt', {time}) : '';
}

function windowLabel(name: string, textFor: SubscriptionAccountActions['text']): string {
  if (name === 'rolling') return textFor('window5h');
  if (name === 'weekly') return textFor('window7d');
  if (name === 'monthly') return textFor('window30d');
  return name;
}

export function createSubscriptionAccountView(root: HTMLElement, actions: SubscriptionAccountActions) {
  const textFor = actions.text;
  const doc = root.ownerDocument;
  const title = doc.createElement('h4');
  const list = doc.createElement('ul');
  const details = doc.createElement('details');
  details.className = 'oauth-account-details';
  const detailsSummary = createDisclosureSummary(doc);
  details.append(detailsSummary, list);
  details.open = true;
  details.hidden = true;
  const toolbar = doc.createElement('div');
  const header = doc.createElement('div');
  const notice = doc.createElement('p');
  const empty = doc.createElement('p');
  const usageNote = doc.createElement('p');
  const usageWindow = doc.createElement('p');
  title.textContent = textFor('heading');
  title.tabIndex = -1;
  list.className = 'oauth-account-list';
  list.setAttribute('role', 'list');
  toolbar.className = 'oauth-account-actions';
  notice.className = 'oauth-account-notice';
  notice.setAttribute('role', 'status');
  root.classList.add('oauth-account-inventory');
  header.className = 'oauth-account-toolbar';
  header.append(title, toolbar);
  empty.className = 'oauth-account-empty';
  empty.textContent = textFor('empty');
  empty.hidden = true;
  usageNote.className = 'oauth-account-help oauth-account-usage-note';
  usageNote.hidden = true;
  usageWindow.className = 'oauth-account-notice oauth-account-usage-window';
  usageWindow.hidden = true;
  root.replaceChildren(header, notice, empty, details, usageNote, usageWindow);
  let snapshot: SubscriptionAccounts | null = null;
  let pending = false;
  let failure = false;
  let refreshFailed = false;
  let editing: string | null = null;
  let keyForm: HTMLElement | null = null;
  let buttons = new Map<string, HTMLButtonElement>();
  const isCurrent = () => actions.isCurrent() && root.contains(title);

  function updateBusy() {
    for (const button of buttons.values()) button.setAttribute('aria-disabled', String(pending));
    notice.textContent = pending ? textFor('working')
      : failure ? textFor('actionFailed')
      : refreshFailed ? textFor('loadFailed')
      : !snapshot ? textFor('loading')
      : snapshot.accounts.length > 1 && snapshot.selectedId === null ? textFor('noneSelected') : '';
  }

  async function run(command?: () => Promise<void | false>) {
    if (pending || !isCurrent() || (command && refreshFailed)) return;
    pending = true;
    failure = false;
    updateBusy();
    let awaitingAcknowledgement = !!command;
    try {
      const result = await command?.();
      awaitingAcknowledgement = false;
      if (result !== false && isCurrent()) await actions.refresh(true);
    } catch {
      if (isCurrent()) {
        failure = awaitingAcknowledgement; // Never project raw server diagnostics.
        present(snapshot, true);
      }
    } finally {
      pending = false;
      if (isCurrent()) updateBusy();
    }
  }

  function button(key: string, text: string, onClick: () => void, aria = text, danger = false) {
    const variant = danger ? 'danger' : key === 'add' ? 'primary' : key === 'refresh' ? 'ghost' : 'secondary';
    const control = createButton({label: text, size: 'sm', wrap: true, variant, onClick: () => {
        if (isCurrent() && !pending && buttons.get(key) === control) onClick();
      }}, doc);
    control.setAttribute('aria-label', aria);
    buttons.set(key, control);
    return control;
  }

  function present(snapshotValue: SubscriptionAccounts | null, error = false) {
    if (!isCurrent()) return;
    if (snapshot === snapshotValue && refreshFailed === error && buttons.size) return;
    const previousFocus = [...buttons].find(([, control]) => control === doc.activeElement)?.[0];
    const hadFocus = root.contains(doc.activeElement);
    snapshot = snapshotValue;
    refreshFailed = error;
    empty.hidden = error || snapshot?.accounts.length !== 0;
    presentUsage(snapshotValue?.usage ?? null, error);
    if (!error) failure = false;
    editing = null;
    keyForm = null;
    buttons = new Map();
    toolbar.replaceChildren();
    list.replaceChildren();
    if (error) toolbar.append(button('retry', textFor('refresh'), () => void run()));
    else if (snapshot) {
      if (actions.multiAccount && (actions.addOauth || actions.addKey)) {
        toolbar.append(button('add', textFor('add'), () => {
          if (actions.addKey) openKeyForm(null);
          else void run(actions.addOauth!);
        }));
      }
      toolbar.append(button('refresh', textFor('refresh'), () => void run()));
    }
    const accounts = snapshot?.accounts ?? [];
    const unknownTokens = snapshotValue?.usage?.status !== 'unavailable'
      ? (snapshotValue?.usage?.unknown?.tokens ?? 0) : 0;
    const totalTokens = accounts.reduce((sum, account) => sum + (account.usage?.tokens ?? 0), 0)
      + unknownTokens;
    const used = accounts.map(account => quotaUsed(account.quota))
      .filter((value): value is number => value !== null);
    const quotaLoading = snapshot?.quotaState?.phase === 'loading'
      && accounts.length > 0;
    details.hidden = accounts.length === 0;
    detailsSummary.textContent = accounts.length === 0 ? textFor('heading')
      : used.length
        ? textFor('accountDetails', {n: accounts.length, tokenText: compactTokens(totalTokens),
                                     used: Math.max(...used)})
        : quotaLoading
        ? textFor('accountDetailsReading', {n: accounts.length, tokenText: compactTokens(totalTokens)})
        : textFor('accountDetailsNoQuota', {n: accounts.length, tokenText: compactTokens(totalTokens)});
    const aliases = snapshot?.accounts.map(account => label(account.alias)) ?? [];
    const counts = new Map<string, number>();
    for (const alias of aliases) counts.set(alias, (counts.get(alias) ?? 0) + 1);
    snapshot?.accounts.forEach((account, index) => {
      const alias = aliases[index];
      const ordinal = textFor('number', {n: index + 1});
      const name = alias ? (counts.get(alias) === 1 ? alias : `${alias} · ${ordinal}`) : ordinal;
      const isKimiPlanDefault = snapshotValue?.provider === 'kimi'
        && account.method === 'api_key' && account.isDefault;
      const selected = snapshotValue?.selectedId === account.id || isKimiPlanDefault;
      list.append(accountRow(account, name, alias, selected, snapshotValue?.quotaState));
    });
    const unknown = snapshotValue?.usage?.unknown;
    if (snapshotValue?.usage?.status !== 'unavailable' && unknown && unknown.requests > 0) {
      const row = doc.createElement('li');
      row.className = 'oauth-account-row oauth-account-usage-unknown';
      const label = doc.createElement('span');
      label.textContent = textFor('unknownUsage', {
        requests: unknown.requests,
        tokens: unknown.tokens,
        tokenText: compactTokens(unknown.tokens),
      });
      row.append(label);
      list.append(row);
    }
    updateBusy();
    if (hadFocus) (buttons.get(previousFocus ?? '') ?? title).focus({preventScroll: true});
  }

  function presentUsage(usage: AccountUsageSummary | null, error: boolean) {
    if (!usage || error) {
      usageNote.hidden = true;
      usageWindow.hidden = true;
      return;
    }
    usageNote.textContent = usage.status === 'unavailable'
      ? textFor('usageUnavailable') : textFor('usageNote');
    usageNote.hidden = false;
    const window = usage.window;
    usageWindow.hidden = !window;
    usageWindow.textContent = window
      ? textFor('usageWindow', {from: moment(window.fromMs), to: moment(window.toMs)})
      : '';
  }

  function usageLine(usage: AccountUsageBucket): HTMLElement {
    const line = doc.createElement('p');
    line.className = 'oauth-account-notice oauth-account-usage';
    const tokenText = compactTokens(usage.tokens);
    line.textContent = usage.pricedRequests > 0
      ? textFor('usageWithCost', {requests: usage.requests, tokens: usage.tokens,
                                  tokenText, cost: money(usage.costUsd)})
      : textFor('usage', {requests: usage.requests, tokens: usage.tokens, tokenText});
    return line;
  }

  function quotaBlock(quota: AccountQuota | undefined, keyHint: string,
                      state: SubscriptionAccounts['quotaState'] = undefined): HTMLElement {
    const section = doc.createElement('section');
    section.className = 'oauth-quota oauth-account-quota';
    const heading = doc.createElement('div');
    heading.className = 'oauth-quota-title';
    heading.textContent = textFor('quotaHeading');
    section.append(heading);
    if (!quota || quota.status !== 'ok' || !quota.windows?.length) {
      const unavailable = doc.createElement('div');
      unavailable.className = 'oauth-quota-pending';
      const reason = quota?.reason
        || (state?.phase === 'failed' ? state.reason || 'read_failed' : '');
      unavailable.dataset.quotaReason = reason;
      unavailable.dataset.quotaState = state?.phase === 'loading' && !quota ? 'loading'
        : state?.phase === 'failed' && !quota ? 'failed'
        : quota?.reason ? 'unavailable' : 'idle';
      unavailable.textContent = state?.phase === 'loading' && !quota
        ? textFor('loading')
        : reason
        ? textFor(quotaReasonCopy(reason), {reason})
        : textFor('quotaUnavailable');
      section.append(unavailable);
      return section;
    }
    for (const meter of quota.windows) {
      const rawRemaining = Number(meter.remaining_percent);
      const remaining = Number.isFinite(rawRemaining) ? Math.max(0, Math.min(100, rawRemaining)) : 0;
      const row = doc.createElement('div');
      row.className = 'oauth-quota-row';
      const head = doc.createElement('div');
      head.className = 'oauth-quota-row-head';
      const label = doc.createElement('span');
      label.className = 'oauth-quota-window';
      label.textContent = windowLabel(meter.name, textFor);
      const reset = resetLabel(meter.resets_at, textFor);
      if (reset) {
        const span = doc.createElement('span');
        span.className = 'oauth-quota-reset';
        span.textContent = reset;
        label.append(span);
      }
      const value = doc.createElement('span');
      const percent = (Math.round(remaining * 10) / 10).toFixed(1).replace(/\.0$/, '');
      value.textContent = textFor('quotaRemaining', {remaining: Number(percent)});
      head.append(label, value);
      const track = doc.createElement('div');
      track.className = 'oauth-quota-track';
      const fill = doc.createElement('span');
      fill.className = quotaFillTone(remaining);
      fill.style.width = `${remaining}%`;
      track.append(fill);
      row.append(head, track);
      section.append(row);
    }
    if (keyHint) {
      const hint = doc.createElement('div');
      hint.className = 'oauth-quota-source';
      hint.textContent = keyHint;
      section.append(hint);
    }
    return section;
  }

  function accountRow(account: SubscriptionAccount, name: string, aliasValue: string,
                      selected: boolean, quotaState?: SubscriptionAccounts['quotaState']) {
    const id = account.id;
    const row = doc.createElement('li');
    row.className = 'oauth-account-row';
    row.dataset.accountId = id;
    const heading = doc.createElement('div');
    heading.className = 'oauth-account-heading';
    const alias = doc.createElement('bdi');
    alias.textContent = name;
    const status = doc.createElement('span');
    status.className = `oauth-status-badge ${tones[account.status] || ''}`;
    status.textContent = textFor(statuses[account.status] ?? statuses.unknown);
    heading.append(alias, status);
    if (selected) {
      const badge = doc.createElement('span');
      badge.className = 'oauth-status-badge oauth-account-default';
      badge.textContent = textFor('default');
      heading.append(badge);
    }
    const isKey = account.method === 'api_key';
    const meta = doc.createElement('p');
    meta.className = 'oauth-account-notice oauth-account-meta';
    if (isKey) {
      meta.textContent = account.keyHint
        ? `${textFor('keyShort')} ${compactKeyHint(account.keyHint)}` : '';
      if (account.keyHint) meta.title = account.keyHint;
    } else if (account.expiresAt > 0) {
      const expires = safeLocaleDateTime(account.expiresAt * 1000);
      if (expires) meta.textContent = textFor('expires', {time: expires});
    }
    const commands = doc.createElement('div');
    commands.className = 'oauth-account-actions';
    row.append(heading);
    if (meta.textContent) row.append(meta);
    if (isKey || account.quota) {
      row.append(quotaBlock(account.quota, '', quotaState));
    } else if (quotaState?.phase === 'loading') {
      row.append(quotaBlock(undefined, '', quotaState));
    }
    if (account.usage) {
      row.append(usageLine(account.usage));
      const lastUsed = moment(account.usage.lastUsedAtMs);
      if (lastUsed) {
        const line = doc.createElement('p');
        line.className = 'oauth-account-notice oauth-account-last-used';
        line.textContent = textFor('lastUsed', {time: lastUsed});
        row.append(line);
      }
    }
    row.append(commands);
    if (!refreshFailed) appendActions(commands, {id, name, aliasValue, selected, row, account});
    return row;
  }

  interface Target {
    id: string;
    name: string;
    aliasValue: string;
    selected: boolean;
    row: HTMLElement;
    account: SubscriptionAccount;
  }
  function appendActions(commands: HTMLElement, target: Target) {
    const {id, name, selected, account} = target;
    const rowAction = (kind: string, text: string, click: () => void, danger = false) => {
      const control = button(`${kind}:${id}`, text, click, `${text}: ${name}`, danger);
      commands.append(control);
      return control;
    };
    if (account.method === 'api_key' && actions.rekey) {
      rowAction('rekey', textFor('replaceKey'), () => openKeyForm(target));
    } else if (account.method !== 'api_key' && actions.relogin) {
      rowAction('relogin', textFor('relogin'), () => void run(() => actions.relogin!(id, name)));
    }
    if (actions.rename) rowAction('rename', textFor('rename'), () => openRename(target));
    if (actions.select && !selected) rowAction('default', textFor('makeDefault'), () => void run(() => actions.select!(id)));
    if (actions.remove) rowAction('remove', textFor('remove'), () => void run(async () => {
      if (!await actions.confirmRemove(name) || !isCurrent() || !list.contains(target.row)) return false;
      return actions.remove!(id);
    }), true);
  }

  function openRename({id, name, aliasValue, row}: Target) {
    if (editing !== null) return;
    editing = id;
    const field = createField({label: textFor('alias', {name}), value: aliasValue, required: true}, doc);
    const input = field.control as HTMLInputElement;
    input.autocomplete = 'off';
    input.maxLength = 128;
    const form = doc.createElement('form');
    form.className = 'oauth-account-edit';
    const close = () => {
      form.remove();
      editing = null;
      buttons.get(`rename:${id}`)?.focus();
    };
    form.append(field.el, createButton({label: textFor('save'), type: 'submit', size: 'sm'}, doc),
      createButton({label: textFor('cancel'), size: 'sm', onClick: close}, doc));
    form.addEventListener('submit', event => {
      event.preventDefault();
      const alias = label(input.value);
      if (!alias || editing !== id || pending || !row.contains(form)) return;
      close();
      void run(() => actions.rename!(id, alias));
    });
    form.addEventListener('keydown', event => {
      if (event.key === 'Escape') { event.stopPropagation(); close(); }
    });
    row.append(form);
    input.focus();
    input.select();
  }

  function openKeyForm(target: Target | null) {
    if (pending || keyForm || !actions.addKey) return;
    const replacing = !!target;
    const form = doc.createElement('form');
    form.className = 'oauth-account-key-form';
    const keyField = createField({label: textFor('keyLabel'), required: true}, doc);
    const keyInput = keyField.control as HTMLInputElement;
    keyInput.type = 'password';
    keyInput.autocomplete = 'off';
    keyInput.placeholder = textFor('keyPlaceholder');
    const aliasField = createField({label: textFor('aliasPlaceholder'), value: target?.aliasValue ?? ''}, doc);
    const aliasInput = aliasField.control as HTMLInputElement;
    aliasInput.autocomplete = 'off';
    aliasInput.maxLength = 128;
    const close = () => {
      form.remove();
      keyForm = null;
      (target ? buttons.get(`rekey:${target.id}`) : buttons.get('add'))?.focus();
    };
    form.append(keyField.el, aliasField.el);
    if (replacing) {
      aliasField.el.hidden = true;
    }
    form.append(createButton({label: textFor('connect'), type: 'submit', size: 'sm', variant: 'primary'}, doc),
      createButton({label: textFor('cancel'), size: 'sm', onClick: close}, doc));
    form.addEventListener('submit', event => {
      event.preventDefault();
      const apiKey = keyInput.value.trim();
      if (!apiKey || pending || keyForm !== form) return;
      const alias = label(aliasInput.value);
      close();
      if (replacing) {
        void run(() => actions.rekey!(target!.id, apiKey));
      } else {
        void run(() => actions.addKey!(apiKey, alias));
      }
    });
    form.addEventListener('keydown', event => {
      if (event.key === 'Escape') { event.stopPropagation(); close(); }
    });
    keyForm = form;
    const anchor = target?.row ?? header;
    if (target) target.row.append(form);
    else root.insertBefore(form, empty);
    keyInput.focus();
  }

  updateBusy();
  return {present};
}
