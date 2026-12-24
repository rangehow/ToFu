/** Settings → 订阅登录 local usage record. One local read per opening paints
 * an overview summary on each tile and, on demand, per-login stats (public-price
 * token equivalent plus a recent-day chart) in the selected detail. Provider
 * meters are a second, independent read: the last reading stays visible while
 * the background refresh runs, and a failed read names its reason without
 * blocking the local record. It never reads credentials or provider billing.
 * Entry: subscriptionUsage.refresh(), called by the retained OAuth panel load.
 */
import {t} from '../../i18n';
import {ApiError, request} from '../../api/transport';
import {createButton, createDisclosureSummary} from '../../ui';
import {brandIconHtml} from '../../core/model-brand-icons';
import {createOAuthAccountClient, type OAuthAccountCommand} from '../../api/oauth-accounts.generated';
import {createOAuthUsageClient, type OAuthLoginUsage, type OAuthPlanQuota,
  type OAuthSubscriptionPriceTier, type OAuthSubscriptionPricing,
  type OAuthUsageSummary} from '../../api/oauth-usage.generated';
import {currentSettingsReadSession} from './panel-read-session';
import {subscriptionDisplayName} from './subscription-guides';

/** Display window of the detail chart; the server projection carries all days. */
const CHART_DAYS = 14;
const SVG_NS = 'http://www.w3.org/2000/svg';

let summary: OAuthUsageSummary | null = null;
let selectedDetail: HTMLElement | null = null;
let generation = 0;
let mountedSession: ReturnType<typeof currentSettingsReadSession> = null;
let usageFlight: Promise<void> | null = null;
let usagePhase: 'loading' | 'ready' | 'failed' = 'loading';
const busy = new Set<string>();

export type SubscriptionQuotaPhase = 'idle' | 'loading' | 'ready' | 'failed';

export interface SubscriptionQuotaReading {
  phase: SubscriptionQuotaPhase;
  quota: OAuthPlanQuota | null;
  planQuotas: Record<string, OAuthPlanQuota>;
  readAt: number | null;
  reason: string;
}

interface QuotaState {
  phase: SubscriptionQuotaPhase;
  planQuotas: Record<string, OAuthPlanQuota>;
  readAt: number | null;
  reason: string;
}

let quotaState: QuotaState = {phase: 'idle', planQuotas: {}, readAt: null, reason: ''};
let quotaInFlight: Promise<void> | null = null;
const quotaListeners = new Set<() => void>();

function usd(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '$0';
  if (value < 0.01) return '$' + value.toFixed(4);
  if (value >= 10_000) return '$' + new Intl.NumberFormat(undefined, {notation: 'compact', maximumFractionDigits: 1}).format(value);
  return '$' + value.toFixed(2);
}

function tokens(value: number): string {
  return new Intl.NumberFormat(undefined, {notation: 'compact', maximumFractionDigits: 1}).format(Math.max(0, value));
}

function count(value: number): string {
  return new Intl.NumberFormat().format(Math.max(0, Math.trunc(value)));
}

function moment(ms: number | null | undefined): string {
  return typeof ms === 'number' && Number.isFinite(ms) ? new Date(ms).toLocaleString() : '';
}

function loginForCard(card: HTMLElement): OAuthLoginUsage | null {
  if (!summary) return null;
  if (card.id === 'oauthClaudeCard') return summary.providers?.claude ?? null;
  if (card.id === 'oauthCodexCard') return summary.providers?.codex ?? null;
  if (card.id === 'oauthKimiCard') return summary.providers?.kimi ?? null;
  const planKey = card.dataset.planKey;
  return planKey ? summary.plans?.[planKey] ?? null : null;
}

function loginForTile(tile: HTMLElement): OAuthLoginUsage | null {
  if (!summary) return null;
  const controls = tile.getAttribute('aria-controls') ?? '';
  if (controls === 'oauthDetailClaude') return summary.providers?.claude ?? null;
  if (controls === 'oauthDetailCodex') return summary.providers?.codex ?? null;
  if (controls === 'oauthDetailKimi') return summary.providers?.kimi ?? null;
  if (controls.startsWith('oauthPlanDetail-')) {
    return summary.plans?.[controls.slice('oauthPlanDetail-'.length)] ?? null;
  }
  return null;
}

export interface SubscriptionValueMeta {
  name: string;
  brand: string;
}

export interface SubscriptionQuotaAggregate {
  used: number;
  window: string;
  capturedAt: number | null;
}

export interface SubscriptionValueRow {
  provider: string;
  name: string;
  brand: string;
  pricing: OAuthSubscriptionPricing;
  accountCount: number;
  periodTokens: number;
  quota: SubscriptionQuotaAggregate | null;
  unitCostUsd: number | null;
  monthlyPriceUsd: number | null;
  selected: OAuthSubscriptionPriceTier | null;
  usageWindow: {fromMs: number; toMs: number} | null;
  lastUsedAtMs: number | null;
  rank: number | null;
}

export interface SubscriptionValueProjection {
  ranked: SubscriptionValueRow[];
  zero: SubscriptionValueRow[];
  unranked: SubscriptionValueRow[];
}

/** Every catalogue plan bills monthly; the window is the plan period, not a knob. */
const VALUE_PERIOD_DAYS = 30;

export function periodTokenCount(login: OAuthLoginUsage | null | undefined, nowMs: number): number {
  if (!login?.days) return 0;
  const end = new Date(nowMs);
  const start = new Date(Date.UTC(end.getUTCFullYear(), end.getUTCMonth(),
                                 end.getUTCDate() - (VALUE_PERIOD_DAYS - 1)));
  const startKey = start.toISOString().slice(0, 10);
  const endKey = end.toISOString().slice(0, 10);
  let total = 0;
  for (const [day, row] of Object.entries(login.days)) {
    if (day >= startKey && day <= endKey) total += row.tokens || 0;
  }
  return total;
}

/** One subscription's quota reading: the tightest account in the longest window. */
export function aggregateQuota(quota: OAuthPlanQuota | undefined): SubscriptionQuotaAggregate | null {
  if (!quota || quota.status !== 'ok') return null;
  const sources = [quota, ...Object.values(quota.accounts ?? {})];
  const byWindow = new Map<string, number>();
  let capturedAt = 0;
  for (const source of sources) {
    if (source.status !== 'ok') continue;
    for (const meter of source.windows ?? []) {
      const used = Number(meter.used_percent);
      if (!Number.isFinite(used)) continue;
      byWindow.set(meter.name, Math.max(byWindow.get(meter.name) ?? 0, used));
    }
    if (typeof source.captured_at === 'number' && Number.isFinite(source.captured_at)) {
      capturedAt = Math.max(capturedAt, source.captured_at);
    }
  }
  if (!byWindow.size) return null;
  const name = ['monthly', 'weekly', 'rolling'].find(key => byWindow.has(key))
    ?? [...byWindow.keys()][0];
  return {used: Math.max(0, Math.min(100, byWindow.get(name)!)), window: name,
    capturedAt: capturedAt || null};
}

function tierPrice(tier: OAuthSubscriptionPriceTier): string {
  const amount = tier.currency === 'USD' ? '$' + tier.amount : '¥' + tier.amount;
  return tier.unit === 'member'
    ? t('settings.subscriptionValueTierMember', {name: tier.name, price: amount})
    : t('settings.subscriptionValueTierPlan', {name: tier.name, price: amount});
}

/** Pure ranking projection; the renderer owns wording and DOM. */
export function computeSubscriptionValues(
  usage: OAuthUsageSummary,
  meta: (provider: string) => SubscriptionValueMeta,
  nowMs = Date.now(),
  planQuotas: Record<string, OAuthPlanQuota> = {},
): SubscriptionValueProjection {
  const prices = usage.subscriptionPricing?.providers ?? {};
  const providers = new Set<string>([
    ...Object.keys(usage.providers ?? {}), ...Object.keys(usage.plans ?? {}),
    ...Object.keys(planQuotas), ...Object.keys(prices),
  ]);
  const ranked: SubscriptionValueRow[] = [], zero: SubscriptionValueRow[] = [], unranked: SubscriptionValueRow[] = [];
  for (const provider of providers) {
    const login = usage.providers?.[provider] ?? usage.plans?.[provider] ?? null;
    const pricing: OAuthSubscriptionPricing = prices[provider]
      ?? {status: 'unknown', tiers: [], accountCount: 0, missing: 'not_published'};
    const accountCount = Math.max(0, Math.trunc(Number(pricing.accountCount) || 0));
    if (!accountCount && (login?.requests ?? 0) <= 0) continue;
    const info = meta(provider);
    const tokens = periodTokenCount(login, nowMs);
    const quota = aggregateQuota(planQuotas[provider]);
    const selected = pricing.selected ?? null;
    const price = typeof pricing.monthlyPriceUsd === 'number' && pricing.monthlyPriceUsd > 0
      ? pricing.monthlyPriceUsd : null;
    const unit = price !== null && tokens > 0 ? price / (tokens / 1_000_000) : null;
    const row: SubscriptionValueRow = {
      provider, name: info.name, brand: info.brand, pricing, accountCount,
      periodTokens: tokens, quota, unitCostUsd: unit, monthlyPriceUsd: price,
      selected, usageWindow: usage.window ?? null,
      lastUsedAtMs: login?.lastUsedAtMs ?? null, rank: null,
    };
    if (unit !== null) ranked.push(row);
    else if (price !== null && tokens === 0) zero.push(row);
    else unranked.push(row);
  }
  ranked.sort((a, b) => (a.unitCostUsd! - b.unitCostUsd!) || a.name.localeCompare(b.name));
  ranked.forEach((row, index) => { row.rank = index + 1; });
  zero.sort((a, b) => a.name.localeCompare(b.name));
  unranked.sort((a, b) => a.name.localeCompare(b.name));
  return {ranked, zero, unranked};
}

function metaForProvider(provider: string): SubscriptionValueMeta {
  const ids: Record<string, string> = {
    claude: 'oauthClaudeCard',
    codex: 'oauthCodexCard',
    kimi: 'oauthKimiCard',
    antigravity: 'oauthDetailAntigravity',
  };
  const card = document.getElementById(ids[provider] ?? `oauthPlanDetail-${provider}`);
  const holder = card?.closest<HTMLElement>('[data-subscription-brand]') ?? card;
  const fallback = card?.querySelector<HTMLElement>('.oauth-provider-name')?.textContent?.trim() || provider;
  return {
    name: subscriptionDisplayName(provider, fallback),
    brand: holder?.dataset.subscriptionBrand || '',
  };
}

function missingText(pricing: OAuthSubscriptionPricing): string {
  if (pricing.missing === 'tier_unknown') return t('settings.subscriptionValueMissingTier');
  if (pricing.missing === 'tier_cleared') return t('settings.subscriptionValueMissingTierCleared');
  if (pricing.missing === 'tier_selection_invalid') return t('settings.subscriptionValueMissingTierInvalid');
  if (pricing.missing === 'exchange_rate_unavailable') return t('settings.subscriptionValueMissingRate');
  if (pricing.missing === 'account_not_connected') return t('settings.subscriptionValueMissingAccount');
  return t('settings.subscriptionValueMissingNotPublished');
}

function billingText(row: SubscriptionValueRow): string {
  const selected = row.selected!;
  const amount = selected.currency === 'USD' ? '$' + selected.amount : '¥' + selected.amount;
  const price = t('settings.subscriptionValueMonthlyPrice', {amount});
  return row.accountCount > 1
    ? t('settings.subscriptionValueBilling', {price, accounts: row.accountCount, usd: usd(row.monthlyPriceUsd ?? 0)})
    : t('settings.subscriptionValueBillingSingle', {price, usd: usd(row.monthlyPriceUsd ?? 0)});
}

function whyText(row: SubscriptionValueRow, firstUnit: number | null): string {
  const used = row.quota ? Math.round(row.quota.used * 10) / 10 : null;
  if (row.rank === 1) {
    return used === null ? t('settings.subscriptionValueWhyFirstNoQuota')
      : t('settings.subscriptionValueWhyFirst', {used});
  }
  const percent = firstUnit && row.unitCostUsd
    ? Math.round((row.unitCostUsd / firstUnit - 1) * 100) : 0;
  return used === null ? t('settings.subscriptionValueWhyHigherNoQuota', {percent})
    : t('settings.subscriptionValueWhyHigher', {percent, used});
}

function formulaText(row: SubscriptionValueRow): string | null {
  if (!row.selected || row.unitCostUsd === null || row.monthlyPriceUsd === null
      || row.monthlyPriceUsd <= 0) return null;
  const amount = row.selected.currency === 'USD'
    ? '$' + row.selected.amount : '¥' + row.selected.amount;
  const base = {
    price: amount,
    tier: row.selected.name,
    tokens: tokens(row.periodTokens),
    cost: usd(row.unitCostUsd),
  };
  return row.accountCount > 1
    ? t('settings.subscriptionValueFormulaAccounts', {
        ...base, accounts: row.accountCount, usd: usd(row.monthlyPriceUsd)})
    : t('settings.subscriptionValueFormula', base);
}

function selectionBasisText(row: SubscriptionValueRow): string | null {
  if (row.pricing.selectionSource === 'provider' && row.pricing.selectionBasis) {
    return t('settings.subscriptionValueSelectionBasis',
      {basis: row.pricing.selectionBasis});
  }
  return null;
}

function detectionNoteText(row: SubscriptionValueRow): string | null {
  if (row.pricing.selectionSource === 'owner' || !row.pricing.detectionNote) return null;
  return t('settings.subscriptionValueDetectionNote',
    {note: row.pricing.detectionNote});
}

function tierControl(row: SubscriptionValueRow): HTMLElement | null {
  if (row.pricing.tiers.length < 2) return null;
  const wrap = document.createElement('div');
  wrap.className = 'oauth-value-tier';
  const id = `oauthValueTier-${row.provider.replace(/[^a-z0-9_-]/gi, '-')}`;
  const label = document.createElement('label');
  label.className = 'oauth-value-tier-label';
  label.setAttribute('for', id);
  label.textContent = t('settings.subscriptionValueTierLabel');
  const select = document.createElement('select');
  select.id = id;
  select.className = 'oauth-value-tier-select';
  const placeholder = document.createElement('option');
  placeholder.value = '';
  placeholder.textContent = t('settings.subscriptionValueTierPlaceholder');
  select.append(placeholder);
  for (const tier of row.pricing.tiers) {
    const option = document.createElement('option');
    option.value = tier.name;
    option.textContent = tierPrice(tier);
    if (row.selected?.name === tier.name) option.selected = true;
    select.append(option);
  }
  if (!row.selected) placeholder.selected = true;
  select.disabled = busy.has(row.provider);
  select.addEventListener('change', () => {
    void writeTier(row.provider, select.value || null);
  });
  wrap.append(label, select);
  if (row.selected) {
    const clear = createButton({label: t('settings.subscriptionValueTierClear'),
      size: 'sm', disabled: busy.has(row.provider),
      onClick: () => void writeTier(row.provider, null)}, document);
    clear.classList.add('oauth-value-tier-clear');
    wrap.append(clear);
  }
  return wrap;
}

function sourceLine(row: SubscriptionValueRow): HTMLElement {
  const line = document.createElement('p');
  line.className = 'oauth-value-source';
  line.append(t('settings.subscriptionValueSourceLocal',
    {to: moment(row.usageWindow?.toMs) || t('settings.subscriptionValueUnknown')}));
  if (row.quota?.capturedAt) {
    line.append(' · ', t('settings.subscriptionValueSourceQuota', {time: moment(row.quota.capturedAt * 1000)}));
  }
  if (row.selected) {
    const label = t('settings.subscriptionValueSourceChecked', {date: row.selected.checkedAt});
    line.append(' · ');
    if (row.selected.sourceUrl.startsWith('https://')) {
      const link = document.createElement('a');
      link.href = row.selected.sourceUrl;
      link.target = '_blank';
      link.rel = 'noopener noreferrer';
      link.textContent = label;
      line.append(link);
    } else line.append(label);
  }
  return line;
}

function valueMetric(value: string, label: string, unit = '', hero = false): HTMLElement {
  const cell = document.createElement('span');
  cell.className = 'oauth-value-metric' + (hero ? ' oauth-value-metric-hero' : '');
  const strong = document.createElement('span');
  strong.className = 'oauth-value-number';
  if (unit && value) {
    const suffix = document.createElement('span');
    suffix.className = 'oauth-value-unit';
    suffix.textContent = unit;
    strong.append(document.createTextNode(value), suffix);
  } else {
    strong.textContent = value;
  }
  const caption = document.createElement('span');
  caption.className = 'oauth-value-label';
  caption.textContent = label;
  cell.append(strong, caption);
  return cell;
}

function valueDetails(row: SubscriptionValueRow, firstUnit: number | null): HTMLElement {
  const detail = document.createElement('div');
  detail.className = 'oauth-value-detail';
  const add = (text: string | null, className = '') => {
    if (!text) return;
    const line = document.createElement('p');
    line.className = className;
    line.textContent = text;
    detail.append(line);
  };
  if (row.pricing.status === 'known' && row.monthlyPriceUsd !== null) {
    add(formulaText(row) ?? billingText(row), 'oauth-value-formula');
    add(row.rank === null ? t('settings.subscriptionValueWhyZero') : whyText(row, firstUnit));
    add(selectionBasisText(row));
  } else {
    add(missingText(row.pricing), 'oauth-value-formula');
    add(detectionNoteText(row));
    if (row.pricing.tiers.length) add(t('settings.subscriptionValueTiers',
      {tiers: row.pricing.tiers.map(tierPrice).join(' · ')}));
    // Show each official tier's own cost without guessing the purchased tier.
    if (row.pricing.tiers.length > 1 && row.periodTokens > 0) {
      for (const tier of row.pricing.tiers) {
        if (typeof tier.amountUsd !== 'number') continue;
        const cost = tier.amountUsd * Math.max(1, row.accountCount) / (row.periodTokens / 1_000_000);
        add(t('settings.subscriptionValueTierCost', {tier: tierPrice(tier), cost: usd(cost)}));
      }
    }
  }
  const control = tierControl(row);
  if (control) detail.append(control);
  detail.append(sourceLine(row));
  return detail;
}

function valueRow(row: SubscriptionValueRow, firstUnit: number | null, open: boolean): HTMLElement {
  const item = document.createElement('li');
  item.className = 'oauth-value-row' + (row.rank === 1 ? ' oauth-value-row-first' : '');
  item.dataset.provider = row.provider;
  const fold = document.createElement('details');
  fold.open = open;
  const headline = createDisclosureSummary(document);
  headline.classList.add('oauth-value-headline');
  const main = document.createElement('span');
  main.className = 'oauth-value-main';
  const marker = document.createElement('span');
  marker.className = row.rank === null ? 'oauth-value-unknown' : 'oauth-value-rank';
  marker.textContent = row.rank === null ? '—' : String(row.rank);
  if (row.rank === null) marker.setAttribute('aria-hidden', 'true');
  const icon = document.createElement('span');
  icon.className = 'oauth-value-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.innerHTML = brandIconHtml(row.brand || 'generic', 20);
  const identity = document.createElement('span');
  identity.className = 'oauth-value-identity';
  const name = document.createElement('bdi');
  name.className = 'oauth-value-name';
  name.textContent = row.name;
  identity.append(name);
  const meta = [row.accountCount ? t('settings.subscriptionValueAccounts', {n: row.accountCount}) : '',
    row.selected?.name || (row.pricing.missing?.startsWith('tier_')
      ? t('settings.subscriptionValueChooseTier') : '')].filter(Boolean);
  if (meta.length) {
    const subline = document.createElement('span');
    subline.className = 'oauth-value-label';
    subline.textContent = meta.join(' · ');
    identity.append(subline);
  }
  main.append(marker, icon, identity);
  const unknown = t('settings.subscriptionValueUnknown');
  const cost = row.unitCostUsd !== null ? usd(row.unitCostUsd) : '';
  const costText = cost ? t('settings.subscriptionValueUnitCostValue', {cost}) : '';
  const splitCost = cost && costText.startsWith(cost);
  const value = cost ? (splitCost ? cost : costText) : (row.monthlyPriceUsd !== null ? '—' : unknown);
  const quota = row.quota;
  let quotaValue = unknown;
  let quotaUnit = '';
  if (quota) {
    quotaValue = `${Math.round(quota.used * 10) / 10}%`;
    quotaUnit = `/ ${Math.round((100 - quota.used) * 10) / 10}%`;
  } else if ((summary?.plans?.[row.provider] || row.provider === 'codex' || row.provider === 'claude' || row.provider === 'kimi')
    && quotaState.phase === 'loading') {
    quotaValue = t('settings.subscriptionValueQuotaReadingShort');
  }
  headline.append(main,
    valueMetric(value, t('settings.subscriptionValueUnitCostLabel'), splitCost ? costText.slice(cost.length) : '', !!cost),
    valueMetric(tokens(row.periodTokens), t('settings.subscriptionValueTokensLabel')),
    valueMetric(quotaValue, t('settings.subscriptionValueQuotaUsedLeft'), quotaUnit));
  fold.append(headline, valueDetails(row, firstUnit));
  item.append(fold);
  return item;
}

function paintValue(): void {
  const section = document.getElementById('oauthSubscriptionValue');
  if (!section) return;
  section.hidden = false;
  const projection = summary ? computeSubscriptionValues(
    summary, metaForProvider, Date.now(), quotaState.planQuotas) : {ranked: [], zero: [], unranked: []};
  const ranked = document.getElementById('oauthSubscriptionValueRanked');
  const zeroList = document.getElementById('oauthSubscriptionValueZeroList');
  const zeroGroup = document.getElementById('oauthSubscriptionValueZero');
  const unrankedList = document.getElementById('oauthSubscriptionValueUnrankedList');
  const unrankedGroup = document.getElementById('oauthSubscriptionValueUnranked');
  const rate = document.getElementById('oauthSubscriptionValueRate');
  const firstUnit = projection.ranked[0]?.unitCostUsd ?? null;
  // Quota and directory can arrive while a row is in use; keep its disclosure
  // and keyboard focus by subscription identity, even when a tier re-ranks it.
  const expanded = new Set([...section.querySelectorAll<HTMLDetailsElement>('.oauth-value-row > details[open]')]
    .map(fold => fold.parentElement!.dataset.provider));
  const active = document.activeElement;
  const focused = active?.closest<HTMLElement>('.oauth-value-row')?.dataset.provider;
  const render = (list: HTMLElement | null, rows: SubscriptionValueRow[]) => {
    list?.replaceChildren(...rows.map(row => valueRow(row, firstUnit, expanded.has(row.provider))));
  };
  render(ranked, projection.ranked);
  render(zeroList, projection.zero);
  render(unrankedList, projection.unranked);
  if (focused) {
    const row = [...section.querySelectorAll<HTMLElement>('.oauth-value-row')]
      .find(row => row.dataset.provider === focused);
    const control = active instanceof HTMLSelectElement ? row?.querySelector('select')
      : active?.classList.contains('oauth-value-tier-clear') ? row?.querySelector<HTMLButtonElement>('.oauth-value-tier-clear')
      : active instanceof HTMLAnchorElement ? row?.querySelector('a') : null;
    if (control && !control.matches(':disabled')) control.focus({preventScroll: true});
    else row?.querySelector('summary')?.focus({preventScroll: true});
  }
  if (zeroGroup) zeroGroup.hidden = projection.zero.length === 0;
  if (unrankedGroup) unrankedGroup.hidden = projection.unranked.length === 0;
  const exchange = summary?.subscriptionPricing?.exchangeRate;
  if (rate) {
    rate.textContent = exchange?.usdToCny
      ? t('settings.subscriptionValueRate', {rate: exchange.usdToCny.toFixed(2), source: exchange.source})
      : '';
  }
  const hasRows = !!(projection.ranked.length || projection.zero.length || projection.unranked.length);
  const columnsHeader = document.getElementById('oauthSubscriptionValueColumns');
  if (columnsHeader) columnsHeader.hidden = !hasRows;
  paintUsageStatus(hasRows);
  paintQuotaStatus(hasRows);
}

function paintUsageStatus(hasRows: boolean): void {
  const host = document.getElementById('oauthSubscriptionUsageStatus');
  if (!host) return;
  const state = usagePhase === 'ready' ? (hasRows ? '' : 'empty') : usagePhase;
  if (host.dataset.state === state) return;
  host.dataset.state = state;
  host.hidden = !state;
  host.replaceChildren();
  if (!state) return;
  const text = document.createElement('span');
  text.className = 'oauth-value-status-text';
  text.textContent = state === 'loading' ? t('common.loading') : state === 'failed'
    ? t('settings.subscriptionValueReadFailed') : t('settings.subscriptionValueEmpty');
  host.append(text);
  if (state === 'failed') host.append(createButton({label: t('settings.subscriptionValueRetry'),
    size: 'sm', onClick: () => void reloadValue()}, document));
}

function quotaFailureText(reason: string): string {
  if (reason === 'timeout') return t('settings.subscriptionValueQuotaTimeout');
  if (reason === 'network') return t('settings.subscriptionValueQuotaNetwork');
  const match = /^http_(\d{3})$/.exec(reason);
  if (match) return t('settings.subscriptionValueQuotaHttp', {status: match[1]});
  return t('settings.subscriptionValueQuotaUnavailable');
}

/** The quota read's own state; every other value stays visible around it. */
function paintQuotaStatus(hasRows: boolean): void {
  const host = document.getElementById('oauthSubscriptionValueStatus');
  if (!host) return;
  host.replaceChildren();
  if (!hasRows || (quotaState.phase !== 'loading' && quotaState.phase !== 'failed')) {
    host.hidden = true;
    host.dataset.state = quotaState.phase;
    return;
  }
  host.hidden = false;
  host.dataset.state = quotaState.phase;
  const text = document.createElement('span');
  text.className = 'oauth-value-status-text';
  if (quotaState.phase === 'loading') {
    const readAt = moment(quotaState.readAt ? quotaState.readAt * 1000 : null);
    text.textContent = readAt
      ? t('settings.subscriptionValueQuotaReadingLast', {time: readAt})
      : t('settings.subscriptionValueQuotaReading');
  } else {
    text.textContent = t('settings.subscriptionValueQuotaFailed',
      {reason: quotaFailureText(quotaState.reason)});
  }
  host.append(text);
  if (quotaState.phase === 'failed') {
    const retry = createButton({label: t('settings.subscriptionValueQuotaRetry'),
      size: 'sm', onClick: () => void ensureQuotas(true)}, document);
    retry.classList.add('oauth-value-retry');
    host.append(retry);
  }
}

function paintTiles(): void {
  for (const container of [document.getElementById('oauthSignInTiles'), document.getElementById('oauthPlanTiles')]) {
    if (!container) continue;
    for (const tile of container.querySelectorAll<HTMLElement>('.oauth-subscription-tile')) {
      const login = loginForTile(tile);
      const desired = login && login.requests > 0
        ? t('settings.subscriptionUsageTile', {cost: usd(login.costUsd), tokens: tokens(login.tokens)})
        : null;
      const existing = tile.querySelector<HTMLElement>('.oauth-subscription-usage');
      if (desired === null) {
        existing?.remove();
        continue;
      }
      // Idempotent: the container observer re-paints on every childList change.
      if (existing) {
        if (existing.textContent !== desired) existing.textContent = desired;
        continue;
      }
      const line = document.createElement('span');
      line.className = 'oauth-subscription-usage';
      line.textContent = desired;
      tile.append(line);
    }
  }
}

function svgEl(name: string, attrs: Record<string, string>): SVGElement {
  const el = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attrs)) el.setAttribute(key, value);
  return el;
}

function chart(login: OAuthLoginUsage): HTMLElement {
  const today = new Date();
  const days: Array<{key: string; cost: number; tokens: number}> = [];
  for (let back = CHART_DAYS - 1; back >= 0; back--) {
    const date = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate() - back));
    const key = date.toISOString().slice(0, 10);
    const row = login.days[key];
    days.push({key, cost: row?.costUsd ?? 0, tokens: row?.tokens ?? 0});
  }
  const max = Math.max(0, ...days.map(day => day.cost));
  // The plot stretches to its container (preserveAspectRatio="none"); axis
  // copy is HTML so labels keep their font size instead of scaling with the
  // bar geometry.
  const svg = svgEl('svg', {viewBox: '0 0 280 44', class: 'oauth-usage-chart', role: 'img',
    preserveAspectRatio: 'none', 'aria-label': t('settings.subscriptionUsageChart', {n: CHART_DAYS})});
  for (const y of [14, 27]) {
    svg.append(svgEl('line', {x1: '0', y1: String(y), x2: '280', y2: String(y),
      class: 'oauth-usage-chart-grid', 'vector-effect': 'non-scaling-stroke'}));
  }
  svg.append(svgEl('line', {x1: '0', y1: '40', x2: '280', y2: '40',
    class: 'oauth-usage-chart-base', 'vector-effect': 'non-scaling-stroke'}));
  days.forEach((day, index) => {
    const positive = day.cost > 0;
    const height = positive ? Math.max(3, (day.cost / max) * 34) : 2;
    const bar = svgEl('rect', {
      x: String(index * 20 + 3), y: String(40 - height), width: '14', height: String(height),
      rx: '1.5', class: positive ? 'oauth-usage-chart-bar' : 'oauth-usage-chart-zero',
    });
    const title = svgEl('title', {});
    title.textContent = t('settings.subscriptionUsageDay', {date: day.key, cost: usd(day.cost), tokens: tokens(day.tokens)});
    bar.append(title);
    svg.append(bar);
  });
  const figure = document.createElement('div');
  figure.className = 'oauth-usage-figure';
  const axis = document.createElement('div');
  axis.className = 'oauth-usage-axis';
  for (const key of [days[0].key, days[CHART_DAYS - 1].key]) {
    const label = document.createElement('span');
    label.textContent = key.slice(5);
    axis.append(label);
  }
  figure.append(svg, axis);
  return figure;
}

function stat(value: string, label: string, unit = ''): HTMLElement {
  const cell = document.createElement('div');
  cell.className = 'oauth-usage-stat';
  const strong = document.createElement('span');
  strong.className = 'oauth-usage-value';
  // The unit keeps the exact display text; it is only a smaller typographic
  // part so the digits carry the hierarchy.
  if (unit && (value.startsWith(unit) || value.endsWith(unit))) {
    const badge = document.createElement('span');
    badge.className = 'oauth-usage-unit';
    badge.textContent = unit;
    if (value.startsWith(unit)) strong.append(badge, value.slice(unit.length));
    else strong.append(value.slice(0, -unit.length), badge);
  } else {
    strong.textContent = value;
  }
  const caption = document.createElement('span');
  caption.className = 'oauth-usage-label';
  caption.textContent = label;
  cell.append(strong, caption);
  return cell;
}

function paintCard(card: HTMLElement): void {
  let section = card.querySelector<HTMLElement>(':scope > .oauth-usage');
  const login = loginForCard(card);
  if (!login || login.requests <= 0) {
    section?.remove();
    return;
  }
  if (section?.dataset.generation === String(generation)) return;
  if (!section) {
    section = document.createElement('section');
    section.className = 'oauth-usage';
    const creditHost = card.querySelector<HTMLElement>(':scope > .oauth-credit-host');
    if (creditHost) card.insertBefore(section, creditHost);
    else card.append(section);
  }
  section.dataset.generation = String(generation);
  section.setAttribute('aria-label', t('settings.subscriptionUsageHeading'));
  const heading = document.createElement('h4');
  heading.className = 'oauth-usage-heading';
  heading.textContent = t('settings.subscriptionUsageHeading');
  const head = document.createElement('div');
  head.className = 'oauth-usage-head';
  head.append(heading);
  const stats = document.createElement('div');
  stats.className = 'oauth-usage-stats';
  const cost = login.pricedRequests > 0 ? usd(login.costUsd) : '—';
  const tokenText = tokens(login.tokens);
  stats.append(
    stat(cost, t('settings.subscriptionUsageEquivalent'), cost.startsWith('$') ? '$' : ''),
    stat(tokenText, t('settings.subscriptionUsageTokens'), /[A-Z]$/.test(tokenText) ? tokenText.slice(-1) : ''),
    stat(count(login.requests), t('settings.subscriptionUsageRequests')),
  );
  const notes = document.createElement('div');
  notes.className = 'oauth-usage-notes';
  const note = document.createElement('p');
  note.className = 'oauth-usage-note';
  note.textContent = t('settings.subscriptionUsageNote');
  notes.append(note);
  section.replaceChildren(head, stats, chart(login), notes);
  const window = summary?.window;
  if (window) {
    const line = document.createElement('p');
    line.className = 'oauth-usage-note';
    line.textContent = t('settings.oauthAccountsUsageWindow', {from: moment(window.fromMs), to: moment(window.toMs)});
    notes.append(line);
  }
  const lastUsed = moment(login.lastUsedAtMs);
  if (lastUsed) {
    const line = document.createElement('p');
    line.className = 'oauth-usage-note';
    line.textContent = t('settings.oauthAccountLastUsed', {time: lastUsed});
    notes.append(line);
  }
}

function paintDetails(): void {
  if (selectedDetail?.isConnected) paintCard(selectedDetail);
}

/** Reuse the directory selection; charts are built only when opened. */
function showDetail(card: HTMLElement | null): void {
  if (!card) {
    selectedDetail = null;
    return;
  }
  selectedDetail = card.dataset.planKey
    ? card
    : card.querySelector<HTMLElement>('.oauth-provider-card') ?? card;
  paintDetails();
}

function paint(): void {
  paintTiles();
  paintValue();
  paintDetails();
}

function mount(session: NonNullable<typeof mountedSession>): void {
  mountedSession = session;
  const observers: MutationObserver[] = [];
  const watch = (ids: string[], render: () => void) => {
    const observer = new MutationObserver(render);
    observers.push(observer);
    for (const id of ids) {
      const node = document.getElementById(id);
      if (node) observer.observe(node, {childList: true});
    }
  };
  // Tile append/remove callbacks only update tiles. A plan roster replacement
  // can resolve names for the rank rows, but unrelated tile/chart work cannot.
  watch(['oauthSignInTiles', 'oauthPlanTiles'], paintTiles);
  watch(['oauthPlanKeyCards'], () => { if (summary) { paintValue(); paintDetails(); } });
  session.scope.signal.addEventListener('abort', () => {
    for (const observer of observers) observer.disconnect();
    document.querySelectorAll('.oauth-subscription-usage, .oauth-usage, .oauth-plan-quota').forEach(node => node.remove());
    document.getElementById('oauthSubscriptionValueRanked')?.replaceChildren();
    document.getElementById('oauthSubscriptionValueZeroList')?.replaceChildren();
    document.getElementById('oauthSubscriptionValueUnrankedList')?.replaceChildren();
    busy.clear();
    summary = null;
    selectedDetail = null;
    generation++;
    mountedSession = null;
    usageFlight = null;
    usagePhase = 'loading';
    quotaInFlight = null;
    const value = document.getElementById('oauthSubscriptionValue');
    if (value) value.hidden = true;
  }, {once: true});
}

async function writeTier(provider: string, tier: string | null): Promise<void> {
  const revision = summary?.subscriptionPricing?.revision;
  if (typeof revision !== 'number') return;
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return;
  busy.add(provider);
  paintValue();
  try {
    const client = createOAuthAccountClient({
      get: path => request(path, {signal: session.scope.signal}),
      post: (path, json) => request(path, {method: 'POST', json}),
    });
    const body: OAuthAccountCommand = tier === null
      ? {action: 'clear_tier', provider, expected_revision: revision}
      : {action: 'select_tier', provider, tier, expected_revision: revision};
    await client.command(body);
  } catch {
    // A revision conflict or failed write leaves the committed choice in
    // place; re-read it below instead of painting an optimistic selection.
  } finally {
    if (session.isCurrent() && mountedSession === session) busy.delete(provider);
  }
  // A read started before the acknowledgement may still carry the old tier.
  if (!session.isCurrent() || mountedSession !== session) return;
  await usageFlight;
  if (session.isCurrent() && mountedSession === session) await reloadValue();
}

async function loadUsage(): Promise<{ok: boolean; data: OAuthUsageSummary | null}> {
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return {ok: false, data: null};
  const client = createOAuthUsageClient({get: path => request(path, {signal: session.scope.signal})});
  try {
    const data = await client.usage();
    if (!session.isCurrent()) return {ok: false, data: null};
    return data && data.status !== 'unavailable' ? {ok: true, data} : {ok: false, data: null};
  } catch {
    return {ok: false, data: null}; // A failed read leaves the cards untouched.
  }
}

function quotaFailureReason(error: unknown): string {
  if (error instanceof ApiError) {
    if (error.code === 'timeout') return 'timeout';
    if (error.status > 0) return `http_${error.status}`;
    return 'network';
  }
  return 'network';
}

async function loadQuotas(session: NonNullable<ReturnType<typeof currentSettingsReadSession>>):
    Promise<{ok: boolean; planQuotas: Record<string, OAuthPlanQuota>;
             readAt: number | null; reason: string}> {
  const client = createOAuthUsageClient({get: path => request(path, {signal: session.scope.signal})});
  try {
    const data = await client.quotas();
    if (!session.isCurrent()) return {ok: false, planQuotas: {}, readAt: null, reason: 'stale'};
    if (!data || data.status === 'unavailable') {
      return {ok: false, planQuotas: {}, readAt: data?.readAt ?? null,
              reason: data?.reason || 'unavailable'};
    }
    return {ok: true, planQuotas: data.planQuotas ?? {}, readAt: data.readAt ?? null, reason: ''};
  } catch (error) {
    if (!session.isCurrent()) return {ok: false, planQuotas: {}, readAt: null, reason: 'stale'};
    return {ok: false, planQuotas: {}, readAt: null, reason: quotaFailureReason(error)};
  }
}

/** One provider-meter read per opening, shared by every row and account list.
 *  A retained reading stays painted while the refresh runs; a force starts a
 *  new read after an explicit retry, never on every item open. */
function ensureQuotas(force = false): Promise<void> {
  if (quotaInFlight) return quotaInFlight;
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return Promise.resolve();
  if (!force && quotaState.phase !== 'idle') return Promise.resolve();
  const retained = quotaState.planQuotas;
  quotaState = {...quotaState, phase: 'loading', reason: ''};
  const flight = loadQuotas(session).then(result => {
    if (!session.isCurrent() || (mountedSession && mountedSession !== session) || quotaInFlight !== flight) return;
    if (result.ok) {
      quotaState = {phase: 'ready', planQuotas: result.planQuotas,
                    readAt: result.readAt ?? Math.floor(Date.now() / 1000), reason: ''};
      window.dispatchEvent(new CustomEvent('tofu:oauth-quotas-updated', {
        detail: {planQuotas: result.planQuotas, readAt: quotaState.readAt},
      }));
    } else {
      quotaState = {phase: 'failed', planQuotas: retained,
                    readAt: quotaState.readAt, reason: result.reason};
    }
    notifyQuota();
    if (summary) paintValue();
  }).finally(() => { if (quotaInFlight === flight) quotaInFlight = null; });
  quotaInFlight = flight;
  notifyQuota();
  if (summary) paintValue();
  return flight;
}

function notifyQuota(): void {
  for (const listener of [...quotaListeners]) {
    try { listener(); } catch { /* one presenter never blocks its siblings */ }
  }
}

function quotaReading(provider: string): SubscriptionQuotaReading {
  return {phase: quotaState.phase, quota: quotaState.planQuotas[provider] ?? null,
          planQuotas: quotaState.planQuotas, readAt: quotaState.readAt,
          reason: quotaState.reason};
}

function onQuotaChange(listener: () => void): () => void {
  quotaListeners.add(listener);
  return () => quotaListeners.delete(listener);
}

function reloadValue(): Promise<void> {
  if (usageFlight) return usageFlight;
  const session = mountedSession;
  if (!session?.isCurrent()) return Promise.resolve();
  if (!summary) {
    usagePhase = 'loading';
    paintValue();
  }
  const flight = loadUsage().then(read => {
    if (!session.isCurrent() || mountedSession !== session || usageFlight !== flight) return;
    usagePhase = read.ok ? 'ready' : 'failed';
    if (read.ok) {
      summary = read.data;
      generation++;
    }
    paint();
  }).finally(() => { if (usageFlight === flight) usageFlight = null; });
  usageFlight = flight;
  return flight;
}

function refresh(): Promise<void> {
  const session = currentSettingsReadSession();
  if (!session?.isCurrent()) return Promise.resolve();
  const first = mountedSession !== session;
  if (first) mount(session);
  const local = reloadValue();
  if (first) void ensureQuotas(true);
  return local;
}

export const subscriptionUsage = {
  refresh, showDetail, ensureQuotas, quotaReading, onQuotaChange,
};
