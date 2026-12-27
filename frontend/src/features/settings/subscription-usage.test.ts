// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/transport';
import type { OAuthUsageSummary } from '../../api/oauth-usage.generated';
import { aggregateQuota, periodTokenCount, subscriptionUsage } from './subscription-usage';

const { request, session } = vi.hoisted(() => ({
  request: vi.fn(),
  session: { isCurrent: () => true, scope: new AbortController() },
}));
vi.mock('../../api/transport', async (original) => ({
  ...await original<typeof import('../../api/transport')>(), request,
}));
vi.mock('../../i18n', () => ({
  t: (key: string, args?: Record<string, unknown>) => key === 'settings.subscriptionValueUnitCostValue'
    ? `${args?.cost}/1M tokens` : (args ? `${key}:${JSON.stringify(args)}` : key),
}));
vi.mock('./panel-read-session', () => ({ currentSettingsReadSession: () => session }));

const USAGE_PATH = '/api/v4/oauth/usage';
const NativeNumberFormat = Intl.NumberFormat;
// compactTokens uses Intl.NumberFormat(undefined); pin default locale so zh-CN hosts don't format 1.2M as 123.5万.
vi.spyOn(Intl, 'NumberFormat').mockImplementation(function (locales?: Intl.LocalesArgument, options?: Intl.NumberFormatOptions) {
  return new NativeNumberFormat(locales === undefined ? 'en-US' : locales, options);
});
const QUOTAS_PATH = '/api/v4/oauth/usage/quotas';
const COMMANDS_PATH = '/api/v4/oauth/accounts/commands';

function login(costUsd: number, requests = 3, priced = requests) {
  const today = new Date().toISOString().slice(0, 10);
  return {
    requests, tokens: 1_234_567, costUsd, pricedRequests: priced,
    firstUsedAtMs: Date.UTC(2026, 10, 1), lastUsedAtMs: Date.UTC(2026, 10, 24),
    days: { [today]: { requests, tokens: 1_234_567, costUsd } },
  };
}

const tier = (name: string, amount: number, currency: 'USD' | 'CNY', amountUsd: number) => ({
  name, amount, currency, period: 'month' as const, unit: 'plan' as const, amountUsd,
  sourceUrl: 'https://prices.example.test', checkedAt: '2026-11-25',
});

function planQuotasFixture() {
  return {
    'glm-coding-plan': {
      source: 'provider_api' as const, status: 'ok' as const, captured_at: 1,
      windows: [
        {name: 'rolling', used_percent: 30, remaining_percent: 70, resets_at: 1_795_273_200},
        {name: 'weekly', used_percent: 100, remaining_percent: 0},
        {name: 'monthly', used_percent: 50, remaining_percent: 50},
      ],
    },
    opencode_go: {
      source: 'provider_api' as const, status: 'ok' as const, captured_at: 1,
      accounts: {
        a: {source: 'provider_api' as const, status: 'ok' as const, captured_at: 1,
          windows: [{name: 'monthly', used_percent: 40, remaining_percent: 60},
            {name: 'weekly', used_percent: 90, remaining_percent: 10}]},
        b: {source: 'provider_api' as const, status: 'ok' as const, captured_at: 2,
          windows: [{name: 'monthly', used_percent: 75, remaining_percent: 25}]},
      },
    },
  };
}

function quotasFixture() {
  return {status: 'ok' as const, readAt: 1_764_000_000, planQuotas: planQuotasFixture()};
}

function summary(): OAuthUsageSummary {
  const old = new Date(Date.now() - 40 * 86_400_000).toISOString().slice(0, 10);
  const bailian = login(4.5, 1);
  bailian.days[old] = {requests: 1, tokens: 999_999, costUsd: 9};
  return {
    source: 'local_record',
    providers: { claude: login(12.34), codex: login(56.78), kimi: login(0, 3, 0) },
    plans: { 'glm-coding-plan': login(4.5, 1), bailian_coding_plan: bailian,
      opencode_go: login(39.12, 2) },
    subscriptionPricing: {
      exchangeRate: {usdToCny: 7, source: 'api', updatedAt: 1},
      revision: 7,
      providers: {
        claude: {status: 'known', tiers: [tier('Pro', 20, 'USD', 20)],
          selected: tier('Pro', 20, 'USD', 20), selectionSource: 'published',
          accountCount: 1, monthlyPriceUsd: 20},
        bailian_coding_plan: {status: 'known',
          tiers: [tier('Pro', 200, 'CNY', 28.571429)],
          selected: tier('Pro', 200, 'CNY', 28.571429),
          selectionSource: 'published', accountCount: 1,
          monthlyPriceUsd: 28.571429},
        opencode_go: {status: 'ambiguous',
          tiers: [tier('Go', 10, 'USD', 10), tier('Go Plus', 40, 'USD', 40)],
          missing: 'tier_unknown', accountCount: 2},
        'glm-coding-plan': {status: 'unknown', tiers: [], missing: 'not_published',
          accountCount: 1},
      },
    },
    window: { fromMs: Date.UTC(2026, 10, 1), toMs: Date.UTC(2026, 10, 24) },
    conversationsScanned: 4, truncated: false,
  };
}

function tile(controls: string): HTMLButtonElement {
  const button = document.createElement('button');
  button.className = 'oauth-subscription-tile';
  button.setAttribute('aria-controls', controls);
  return button;
}

function card(id: string, planKey?: string, name = id): HTMLElement {
  const section = document.createElement('section');
  section.id = id;
  if (planKey) section.dataset.planKey = planKey;
  section.dataset.subscriptionBrand = 'qwen';
  const heading = document.createElement('h3');
  heading.className = 'oauth-provider-name';
  heading.textContent = name;
  section.append(heading);
  return section;
}

function valueHost(): HTMLElement {
  const section = document.createElement('section');
  section.id = 'oauthSubscriptionValue';
  const ranked = document.createElement('ol');
  ranked.id = 'oauthSubscriptionValueRanked';
  const zero = document.createElement('div');
  zero.id = 'oauthSubscriptionValueZero';
  const zeroList = document.createElement('ul');
  zeroList.id = 'oauthSubscriptionValueZeroList';
  zero.append(zeroList);
  const unranked = document.createElement('div');
  unranked.id = 'oauthSubscriptionValueUnranked';
  const unrankedList = document.createElement('ul');
  unrankedList.id = 'oauthSubscriptionValueUnrankedList';
  unranked.append(unrankedList);
  const rate = document.createElement('p');
  rate.id = 'oauthSubscriptionValueRate';
  const status = document.createElement('div');
  status.id = 'oauthSubscriptionValueStatus';
  status.hidden = true;
  const local = document.createElement('div');
  local.id = 'oauthSubscriptionUsageStatus';
  section.append(ranked, zero, unranked, rate, local, status);
  return section;
}

beforeEach(() => {
  session.scope = new AbortController();
  const signIn = document.createElement('div');
  signIn.id = 'oauthSignInTiles';
  signIn.append(tile('oauthDetailClaude'), tile('oauthDetailCodex'), tile('oauthDetailKimi'),
                tile('oauthDetailAntigravity'));
  const planTiles = document.createElement('div');
  planTiles.id = 'oauthPlanTiles';
  planTiles.append(tile('oauthPlanDetail-glm-coding-plan'),
    tile('oauthPlanDetail-bailian_coding_plan'), tile('oauthPlanDetail-opencode_go'));
  const planCards = document.createElement('div');
  planCards.id = 'oauthPlanKeyCards';
  planCards.append(card('oauthPlanDetail-glm-coding-plan', 'glm-coding-plan', 'GLM Coding Plan'),
    card('oauthPlanDetail-bailian_coding_plan', 'bailian_coding_plan', 'Bailian Coding Plan'),
    card('oauthPlanDetail-opencode_go', 'opencode_go', 'OpenCode Go'));
  document.body.replaceChildren(valueHost(), signIn, planTiles, planCards,
                                card('oauthClaudeCard', undefined, 'Claude'),
                                card('oauthCodexCard', undefined, 'Codex subscription'),
                                card('oauthKimiCard', undefined, 'Kimi Code'));
  request.mockReset().mockImplementation(async (path: string) => {
    if (path === USAGE_PATH) return summary();
    if (path === QUOTAS_PATH) return quotasFixture();
    throw new Error(`unexpected path ${path}`);
  });
});

afterEach(() => {
  session.scope.abort();
  document.body.replaceChildren();
});

describe('subscription usage projection', () => {
  it('paints tile summaries without creating charts until a detail opens', async () => {
    await subscriptionUsage.refresh();
    const tiles = document.querySelectorAll('.oauth-subscription-usage');
    expect(tiles.length).toBe(6); // three OAuth logins and three plans; antigravity has no record
    for (const line of tiles) expect(line.textContent).toContain('$');
    expect(document.querySelector('.oauth-usage')).toBeNull();
    for (const id of ['oauthClaudeCard', 'oauthCodexCard', 'oauthKimiCard', 'oauthPlanDetail-glm-coding-plan']) {
      subscriptionUsage.showDetail(document.getElementById(id));
      const block = document.querySelector(`#${id} > .oauth-usage`);
      expect(block).not.toBeNull();
      expect(block!.querySelectorAll('.oauth-usage-stat').length).toBe(3);
      expect(block!.querySelectorAll('svg.oauth-usage-chart rect').length).toBe(14);
      expect(block!.querySelectorAll('.oauth-usage-figure .oauth-usage-axis span').length).toBe(2);
      expect(block!.querySelectorAll('.oauth-usage-notes .oauth-usage-note').length).toBe(3);
    }
    const claude = document.querySelector('#oauthClaudeCard .oauth-usage')!;
    expect([...claude.querySelectorAll('.oauth-usage-value')].map(node => node.textContent)).toEqual(['$12.34', '1.2M', '3']);
    // The unit is a separate, smaller typographic part; the display text is unchanged.
    expect(claude.querySelector('.oauth-usage-value .oauth-usage-unit')!.textContent).toBe('$');
    expect(claude.querySelectorAll('.oauth-usage-value .oauth-usage-unit').length).toBe(2);
  });

  it('leaves provider meters to the account inventory', async () => {
    subscriptionUsage.showDetail(document.getElementById('oauthPlanDetail-glm-coding-plan'));
    await subscriptionUsage.refresh();
    // The subscription summary paints only the local record. Per-account
    // provider meters belong to the account panel, so a plan-level snapshot
    // must not create a second quota block here.
    expect(document.querySelector('#oauthPlanDetail-glm-coding-plan > .oauth-plan-quota')).toBeNull();
    expect(document.querySelector('#oauthPlanDetail-glm-coding-plan > .oauth-usage')).not.toBeNull();
  });

  it('never turns an unavailable provider reading into a local estimate', async () => {
    request.mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) return {
        status: 'ok', readAt: 1,
        planQuotas: {'glm-coding-plan': {source: 'provider_api', status: 'unavailable', reason: 'entitlement'}},
      };
      throw new Error(`unexpected path ${path}`);
    });
    subscriptionUsage.showDetail(document.getElementById('oauthPlanDetail-glm-coding-plan'));
    await subscriptionUsage.refresh();
    await subscriptionUsage.ensureQuotas();
    expect(document.querySelector('.oauth-plan-quota')).toBeNull();
    // The local record still paints; an absent provider reading only omits meters.
    expect(document.querySelector('#oauthPlanDetail-glm-coding-plan > .oauth-usage')).not.toBeNull();
  });

  it('shows a dash instead of a zero equivalent when nothing was priced', async () => {
    subscriptionUsage.showDetail(document.getElementById('oauthKimiCard'));
    await subscriptionUsage.refresh();
    expect(document.querySelector('#oauthKimiCard .oauth-usage-value')!.textContent).toBe('—');
  });

  it('is idempotent across repeat reads and tile rebuilds', async () => {
    subscriptionUsage.showDetail(document.getElementById('oauthClaudeCard'));
    await subscriptionUsage.refresh();
    await subscriptionUsage.refresh();
    expect(document.querySelectorAll('#oauthSignInTiles .oauth-subscription-usage').length).toBe(3);
    expect(document.querySelectorAll('#oauthClaudeCard > .oauth-usage').length).toBe(1);
    // A presenter rebuilding the tile list keeps the retained summary.
    const signIn = document.getElementById('oauthSignInTiles')!;
    signIn.replaceChildren(tile('oauthDetailClaude'));
    await vi.waitFor(() => {
      expect(signIn.querySelectorAll('.oauth-subscription-usage').length).toBe(1);
    });
  });

  it('shows a retryable usage failure without hiding the comparison shell', async () => {
    request.mockImplementation(async () => ({ source: 'local_record', status: 'unavailable' }));
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-usage')).toBeNull();
    expect(document.querySelector('.oauth-subscription-usage')).toBeNull();
    const status = document.getElementById('oauthSubscriptionUsageStatus')!;
    expect(status.textContent).toContain('settings.subscriptionValueReadFailed');
    request.mockImplementation(async () => summary());
    status.querySelector('button')!.click();
    await vi.waitFor(() => expect(status.hidden).toBe(true));
    expect(document.querySelectorAll('#oauthSubscriptionValueRanked li')).toHaveLength(2);
  });

  it('retires its presentation when the panel read session aborts', async () => {
    subscriptionUsage.showDetail(document.getElementById('oauthClaudeCard'));
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-usage')).not.toBeNull();
    expect(document.getElementById('oauthSubscriptionValue')!.hidden).toBe(false);
    session.scope.abort();
    expect(document.querySelector('.oauth-usage')).toBeNull();
    expect(document.querySelector('.oauth-subscription-usage')).toBeNull();
    expect(document.querySelectorAll('#oauthSubscriptionValueRanked .oauth-value-row').length).toBe(0);
    expect(document.getElementById('oauthSubscriptionValue')!.hidden).toBe(true);
  });

  it('ranks priced subscriptions by effective unit cost', async () => {
    await subscriptionUsage.refresh();
    const rows = [...document.querySelectorAll<HTMLElement>('#oauthSubscriptionValueRanked .oauth-value-row')];
    expect(rows.map(row => row.dataset.provider)).toEqual(['claude', 'bailian_coding_plan']);
    expect(rows[0].querySelector('.oauth-value-rank')!.textContent).toBe('1');
    expect(rows[0].querySelector('.oauth-value-number')!.textContent).toBe('$16.20/1M tokens');
    expect(rows[1].querySelector('.oauth-value-number')!.textContent).toBe('$23.14/1M tokens');
    // The 40-day-old record is outside the monthly window and never buys a better unit cost.
    expect(rows[1].textContent).toContain('settings.subscriptionValueTokensLabel');
    expect(rows[0].textContent).toContain('settings.subscriptionValueWhyFirst');
    expect(rows[1].textContent).toContain('settings.subscriptionValueWhyHigher');
    expect(document.getElementById('oauthSubscriptionValue')!.hidden).toBe(false);
  });

  it('never ranks a subscription whose price is not verifiable', async () => {
    await subscriptionUsage.refresh();
    const ranked = [...document.querySelectorAll<HTMLElement>('#oauthSubscriptionValueRanked .oauth-value-row')]
      .map(row => row.dataset.provider);
    expect(ranked).not.toContain('opencode_go');
    expect(ranked).not.toContain('glm-coding-plan');
    const unranked = [...document.querySelectorAll<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList .oauth-value-row')];
    expect(unranked.map(row => row.dataset.provider))
      .toEqual(expect.arrayContaining(['glm-coding-plan', 'opencode_go']));
    const opencode = unranked.find(row => row.dataset.provider === 'opencode_go')!;
    expect(opencode.querySelector('summary')!.textContent).toContain('settings.subscriptionValueChooseTier');
    expect(opencode.querySelector('details')!.open).toBe(false);
    expect(opencode.querySelector('.oauth-value-rank')).toBeNull();
    expect(opencode.textContent).toContain('settings.subscriptionValueMissingTier');
    expect(opencode.textContent).toContain('settings.subscriptionValueTiers');
    expect(opencode.textContent).not.toContain('settings.subscriptionValueFormula');
    expect(opencode.querySelector('select.oauth-value-tier-select')).not.toBeNull();
    // Each official tier's own unit cost is shown, without choosing one.
    expect(opencode.textContent).toContain('settings.subscriptionValueTierCost');
    expect(opencode.textContent).toContain('"cost":"$16.20"');
    expect(opencode.textContent).toContain('"cost":"$64.80"');
    expect(document.getElementById('oauthSubscriptionValueUnranked')!.hidden).toBe(false);
  });

  it('aggregates a plan quota from its accounts and keeps only the monthly window', () => {
    expect(aggregateQuota(planQuotasFixture().opencode_go)).toEqual({
      used: 75, window: 'monthly', capturedAt: 2,
    });
    expect(aggregateQuota({source: 'provider_api', status: 'unavailable', reason: 'entitlement'})).toBeNull();
  });

  it('counts only tokens inside the monthly billing window', () => {
    const today = new Date();
    const recent = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(),
      today.getUTCDate() - 29)).toISOString().slice(0, 10);
    const old = new Date(Date.UTC(today.getUTCFullYear(), today.getUTCMonth(),
      today.getUTCDate() - 30)).toISOString().slice(0, 10);
    const record = login(1, 2);
    record.days = {
      [recent]: {requests: 1, tokens: 120, costUsd: 1},
      [old]: {requests: 1, tokens: 999, costUsd: 1},
    };
    expect(periodTokenCount(record, Date.now())).toBe(120);
  });

  it('ranks after the owner selects a tier and unranks after clearing', async () => {
    let selected: string | null = null;
    const go = tier('Go', 10, 'USD', 10);
    const plus = tier('Go Plus', 40, 'USD', 40);
    request.mockReset().mockImplementation(async (path: string, options?: {json?: any}) => {
      if (path === USAGE_PATH) {
        const data = summary();
        if (selected) {
          data.subscriptionPricing!.providers.opencode_go = {
            status: 'known', tiers: [go, plus], selected: plus,
            selectionSource: 'owner', accountCount: 2, monthlyPriceUsd: 80,
          };
          data.subscriptionPricing!.revision = 8;
        }
        return data;
      }
      if (path === COMMANDS_PATH) {
        selected = options?.json?.action === 'select_tier' ? options.json.tier : null;
        return {revision: 8};
      }
      throw new Error(`unexpected path ${path}`);
    });

    await subscriptionUsage.refresh();
    const before = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!;
    expect(before.querySelector('.oauth-value-rank')).toBeNull();
    expect(before.textContent).toContain('settings.subscriptionValueMissingTier');
    const select = before.querySelector<HTMLSelectElement>('select.oauth-value-tier-select')!;
    expect(select).not.toBeNull();

    before.querySelector('details')!.open = true;
    select.focus();
    select.value = 'Go Plus';
    select.dispatchEvent(new Event('change', {bubbles: true}));
    await vi.waitFor(() => {
      expect([...document.querySelectorAll<HTMLElement>('#oauthSubscriptionValueRanked .oauth-value-row')]
        .map(row => row.dataset.provider)).toContain('opencode_go');
    });

    const rankedRows = [...document.querySelectorAll<HTMLElement>(
      '#oauthSubscriptionValueRanked .oauth-value-row')];
    expect(rankedRows.map(row => row.dataset.provider))
      .toEqual(['claude', 'bailian_coding_plan', 'opencode_go']);
    expect(rankedRows.map(row => row.querySelector('.oauth-value-number')!.textContent))
      .toEqual([
        expect.stringContaining('$16.20'),
        expect.stringContaining('$23.14'),
        expect.stringContaining('$64.80'),
      ]);
    const ranked = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueRanked [data-provider="opencode_go"]')!;
    expect(ranked.querySelector('.oauth-value-rank')).not.toBeNull();
    expect(ranked.querySelector('details')!.open).toBe(true);
    expect(ranked.contains(document.activeElement)).toBe(true);
    expect(ranked.textContent).toContain('settings.subscriptionValueFormula');
    expect(ranked.textContent).toContain('"price":"$40"');
    expect(ranked.textContent).toContain('"tier":"Go Plus"');
    expect(ranked.textContent).toContain('"tokens":"1.2M"');
    expect(ranked.textContent).toContain('"cost":"$64.80"');

    const clear = ranked.querySelector<HTMLButtonElement>('.oauth-value-tier-clear')!;
    clear.click();
    await vi.waitFor(() => {
      expect([...document.querySelectorAll<HTMLElement>('#oauthSubscriptionValueUnrankedList .oauth-value-row')]
        .map(row => row.dataset.provider)).toContain('opencode_go');
    });

    const calls = request.mock.calls.filter(([path]) => path === COMMANDS_PATH)
      .map(([, options]) => options.json);
    expect(calls).toEqual([
      {action: 'select_tier', provider: 'opencode_go', tier: 'Go Plus', expected_revision: 7},
      {action: 'clear_tier', provider: 'opencode_go', expected_revision: 8},
    ]);
  });

  it('shows a provider claim basis and an undecidable hint', async () => {
    const data = summary();
    data.subscriptionPricing!.providers.codex = {
      status: 'known', tiers: [tier('Plus', 20, 'USD', 20)],
      selected: tier('Plus', 20, 'USD', 20), selectionSource: 'provider',
      selectionBasis: 'Codex token chatgpt_plan_type=plus', accountCount: 1,
      monthlyPriceUsd: 20,
    };
    data.subscriptionPricing!.providers.opencode_go = {
      status: 'ambiguous', tiers: [tier('Go', 10, 'USD', 10), tier('Go Plus', 40, 'USD', 40)],
      missing: 'tier_unknown', detectionNote: 'plan_type=pro matches three Pro tiers',
      accountCount: 2,
    };
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return data;
      throw new Error(`unexpected path ${path}`);
    });

    await subscriptionUsage.refresh();
    const codex = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueRanked [data-provider="codex"]')!;
    expect(codex.textContent).toContain('settings.subscriptionValueSelectionBasis');
    expect(codex.textContent).toContain('chatgpt_plan_type=plus');
    const opencode = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!;
    expect(opencode.textContent).toContain('settings.subscriptionValueDetectionNote');
    expect(opencode.textContent).toContain('plan_type=pro matches three Pro tiers');
  });

  it('keeps a cleared or stale tier unranked without a price', async () => {
    const data = summary();
    data.subscriptionPricing!.providers.opencode_go = {
      status: 'unknown', tiers: [tier('Go', 10, 'USD', 10), tier('Go Plus', 40, 'USD', 40)],
      missing: 'tier_cleared', accountCount: 2,
    };
    data.subscriptionPricing!.providers.tencent_coding_plan = {
      status: 'unknown',
      tiers: [tier('Lite', 40, 'CNY', 5.714286), tier('Pro', 200, 'CNY', 28.571429)],
      missing: 'tier_selection_invalid', selectedTier: 'Retired', accountCount: 1,
    };
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return data;
      throw new Error(`unexpected path ${path}`);
    });

    await subscriptionUsage.refresh();
    const cleared = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!;
    expect(cleared.textContent).toContain('settings.subscriptionValueMissingTierCleared');
    expect(cleared.querySelector('.oauth-value-rank')).toBeNull();
    const stale = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="tencent_coding_plan"]')!;
    expect(stale.textContent).toContain('settings.subscriptionValueMissingTierInvalid');
    expect(stale.querySelector('.oauth-value-rank')).toBeNull();
  });

  it('paints the local record while the provider quota is still loading', async () => {
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) return {status: 'ok', readAt: 1, planQuotas: {}};
      throw new Error(`unexpected path ${path}`);
    });
    subscriptionUsage.showDetail(document.getElementById('oauthClaudeCard'));
    await subscriptionUsage.refresh();
    await subscriptionUsage.ensureQuotas();

    let settle: (value: unknown) => void = () => {};
    const pending = new Promise(resolve => { settle = resolve; });
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) return pending;
      throw new Error(`unexpected path ${path}`);
    });

    const quota = subscriptionUsage.ensureQuotas(true);
    // First phase: metadata, local record and the ranking exist; only the
    // provider meter is still in flight and it says so instead of "Unknown".
    expect(document.querySelector('#oauthClaudeCard .oauth-usage')).not.toBeNull();
    expect(document.querySelectorAll('#oauthSignInTiles .oauth-subscription-usage').length).toBe(3);
    const opencode = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!;
    expect(opencode).not.toBeNull();
    expect(opencode.textContent).toContain('settings.subscriptionValueQuotaReadingShort');
    expect(opencode.textContent).not.toContain('75%');
    const status = document.getElementById('oauthSubscriptionValueStatus')!;
    expect(status.hidden).toBe(false);
    expect(status.textContent).toContain('settings.subscriptionValueQuotaReading');

    opencode.querySelector('details')!.open = true;
    opencode.querySelector('summary')!.focus();
    settle(quotasFixture());
    await quota;
    await vi.waitFor(() => {
      expect(document.querySelector<HTMLElement>(
        '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!.textContent)
        .toContain('75%');
    });
    const settled = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!;
    expect(settled.textContent).not.toContain('settings.subscriptionValueQuotaReadingShort');
    expect(settled.textContent).toContain('settings.subscriptionValueSourceQuota');
    expect(settled.querySelector('details')!.open).toBe(true);
    expect(document.activeElement).toBe(settled.querySelector('summary'));
    expect(document.getElementById('oauthSubscriptionValueStatus')!.hidden).toBe(true);
  });

  it('names a failed provider quota read and retries without hiding local usage', async () => {
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) return {status: 'ok', readAt: 1, planQuotas: {}};
      throw new Error(`unexpected path ${path}`);
    });
    subscriptionUsage.showDetail(document.getElementById('oauthClaudeCard'));
    await subscriptionUsage.refresh();
    await subscriptionUsage.ensureQuotas();

    let attempts = 0;
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) {
        attempts++;
        if (attempts === 1) throw new ApiError('timeout', {status: 0, code: 'timeout'});
        return quotasFixture();
      }
      throw new Error(`unexpected path ${path}`);
    });
    await subscriptionUsage.ensureQuotas(true);

    expect(document.querySelector('#oauthClaudeCard .oauth-usage')).not.toBeNull();
    const status = document.getElementById('oauthSubscriptionValueStatus')!;
    expect(status.hidden).toBe(false);
    expect(status.textContent).toContain('settings.subscriptionValueQuotaFailed');
    expect(status.textContent).toContain('settings.subscriptionValueQuotaTimeout');
    const retry = status.querySelector<HTMLButtonElement>('.oauth-value-retry')!;
    expect(retry).not.toBeNull();
    retry.click();
    await vi.waitFor(() => {
      expect(status.hidden).toBe(true);
    });
    expect(attempts).toBe(2);
    expect(document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="opencode_go"]')!.textContent)
      .toContain('75%');
  });

  it('shares one provider quota read across concurrent callers', async () => {
    let requests = 0;
    let settle: (value: unknown) => void = () => {};
    const pending = new Promise(resolve => { settle = resolve; });
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) { requests++; return pending; }
      throw new Error(`unexpected path ${path}`);
    });
    await subscriptionUsage.refresh();
    const first = subscriptionUsage.ensureQuotas();
    const second = subscriptionUsage.ensureQuotas();
    expect(requests).toBe(1);
    settle(quotasFixture());
    await Promise.all([first, second]);
    expect(requests).toBe(1);
  });

  it('starts one fresh provider read per opening, never per item', async () => {
    let reads = 0;
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) { reads++; return quotasFixture(); }
      throw new Error(`unexpected path ${path}`);
    });
    await subscriptionUsage.refresh();
    await subscriptionUsage.ensureQuotas();
    expect(reads).toBe(1);
    expect(subscriptionUsage.quotaReading('opencode_go').phase).toBe('ready');
    // A detail open reads the retained projection; it never asks again.
    await subscriptionUsage.ensureQuotas();
    expect(reads).toBe(1);
    await subscriptionUsage.refresh();
    expect(reads).toBe(1);
    // A new opening refreshes once.
    session.scope.abort();
    session.scope = new AbortController();
    await subscriptionUsage.refresh();
    await subscriptionUsage.ensureQuotas();
    expect(reads).toBe(2);
  });

  it('does not let a retired quota request block or repaint the next opening', async () => {
    const held: Array<(value: unknown) => void> = [];
    request.mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return summary();
      if (path === QUOTAS_PATH) return new Promise(resolve => held.push(resolve));
      throw new Error(`unexpected path ${path}`);
    });
    await subscriptionUsage.refresh();
    const retired = subscriptionUsage.ensureQuotas();
    session.scope.abort();
    session.scope = new AbortController();
    await subscriptionUsage.refresh();
    expect(held).toHaveLength(2);
    held[1](quotasFixture());
    await subscriptionUsage.ensureQuotas();
    held[0]({status: 'ok', readAt: 1, planQuotas: {}});
    await retired;
    expect(subscriptionUsage.quotaReading('opencode_go').quota).not.toBeNull();
  });

  it('resolves Antigravity display name and brand icon from oauthDetailAntigravity', async () => {
    const agySection = document.createElement('section');
    agySection.id = 'oauthDetailAntigravity';
    agySection.dataset.subscriptionBrand = 'antigravity';
    const heading = document.createElement('h3');
    heading.className = 'oauth-provider-name';
    heading.textContent = 'Antigravity';
    agySection.append(heading);
    document.body.append(agySection);

    const withAgy = summary();
    withAgy.subscriptionPricing!.providers.antigravity = {
      status: 'unknown', tiers: [], accountCount: 1, missing: 'not_published',
    };
    request.mockReset().mockImplementation(async (path: string) => {
      if (path === USAGE_PATH) return withAgy;
      if (path === QUOTAS_PATH) return quotasFixture();
      throw new Error(`unexpected path ${path}`);
    });
    await subscriptionUsage.refresh();
    const row = document.querySelector<HTMLElement>(
      '#oauthSubscriptionValueUnrankedList [data-provider="antigravity"]');
    expect(row).not.toBeNull();
    expect(row!.textContent).toContain('Antigravity');
    expect(row!.querySelector('.stg-brand-icon svg path')?.getAttribute('d')).toMatch(/^M21\.751/);
  });
});
