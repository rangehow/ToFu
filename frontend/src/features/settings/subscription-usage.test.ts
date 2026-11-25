// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { OAuthUsageSummary } from '../../api/oauth-usage.generated';
import { subscriptionUsage } from './subscription-usage';

const { request, session } = vi.hoisted(() => ({
  request: vi.fn(),
  session: { isCurrent: () => true, scope: new AbortController() },
}));
vi.mock('../../api/transport', async (original) => ({
  ...await original<typeof import('../../api/transport')>(), request,
}));
vi.mock('../../i18n', () => ({
  t: (key: string, args?: Record<string, unknown>) => (args ? `${key}:${JSON.stringify(args)}` : key),
}));
vi.mock('./panel-read-session', () => ({ currentSettingsReadSession: () => session }));

const USAGE_PATH = '/api/v4/oauth/usage';

function login(costUsd: number, requests = 3, priced = requests) {
  const today = new Date().toISOString().slice(0, 10);
  return {
    requests, tokens: 1_234_567, costUsd, pricedRequests: priced,
    firstUsedAtMs: Date.UTC(2026, 10, 1), lastUsedAtMs: Date.UTC(2026, 10, 24),
    days: { [today]: { requests, tokens: 1_234_567, costUsd } },
  };
}

function summary(): OAuthUsageSummary {
  return {
    source: 'local_record',
    providers: { claude: login(12.34), codex: login(56.78), kimi: login(0, 3, 0) },
    plans: { 'glm-coding-plan': login(4.5, 1) },
    planQuotas: {
      'glm-coding-plan': {
        source: 'provider_api', status: 'ok', captured_at: 1,
        windows: [
          {name: 'rolling', used_percent: 30, remaining_percent: 70, resets_at: 1_795_273_200},
          {name: 'weekly', used_percent: 100, remaining_percent: 0},
          {name: 'monthly', used_percent: 50, remaining_percent: 50},
        ],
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

function card(id: string, planKey?: string): HTMLElement {
  const section = document.createElement('section');
  section.id = id;
  if (planKey) section.dataset.planKey = planKey;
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
  planTiles.append(tile('oauthPlanDetail-glm-coding-plan'));
  const planCards = document.createElement('div');
  planCards.id = 'oauthPlanKeyCards';
  planCards.append(card('oauthPlanDetail-glm-coding-plan', 'glm-coding-plan'));
  document.body.replaceChildren(signIn, planTiles, planCards,
                                card('oauthClaudeCard'), card('oauthCodexCard'), card('oauthKimiCard'));
  request.mockReset().mockImplementation(async (path: string) => {
    if (path === USAGE_PATH) return summary();
    throw new Error(`unexpected path ${path}`);
  });
});

afterEach(() => {
  session.scope.abort();
  document.body.replaceChildren();
});

describe('subscription usage projection', () => {
  it('paints a tile summary and a detail block per login', async () => {
    await subscriptionUsage.refresh();
    const tiles = document.querySelectorAll('.oauth-subscription-usage');
    expect(tiles.length).toBe(4); // claude, codex, kimi, one plan; antigravity has no record
    for (const line of tiles) expect(line.textContent).toContain('$');
    for (const id of ['oauthClaudeCard', 'oauthCodexCard', 'oauthKimiCard', 'oauthPlanDetail-glm-coding-plan']) {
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

  it('paints the plan\'s own provider meters, never a local estimate', async () => {
    await subscriptionUsage.refresh();
    const quotas = document.querySelectorAll('#oauthPlanDetail-glm-coding-plan > .oauth-plan-quota');
    expect(quotas.length).toBe(1);
    const rows = quotas[0].querySelectorAll('.oauth-quota-row');
    expect(rows.length).toBe(3);
    expect([...rows].map(row => row.querySelector('.oauth-quota-window')!.firstChild!.textContent))
      .toEqual(['quota.window5h', 'quota.window7d', 'quota.windowDays:{"n":30}']);
    expect([...rows].map(row => (row.querySelector('.oauth-quota-track > span') as HTMLElement).style.width))
      .toEqual(['70%', '0%', '50%']);
    expect(rows[0].querySelector('.oauth-quota-reset')).not.toBeNull();
    expect(rows[1].querySelector('.oauth-quota-reset')).toBeNull();
  });

  it('never paints a quota block for an unavailable provider reading', async () => {
    const data = summary();
    data.planQuotas = {'glm-coding-plan': {source: 'provider_api', status: 'unavailable', reason: 'entitlement'}};
    request.mockImplementation(async () => data);
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-plan-quota')).toBeNull();
    // The local record still paints; an absent provider reading only omits meters.
    expect(document.querySelector('#oauthPlanDetail-glm-coding-plan > .oauth-usage')).not.toBeNull();
  });

  it('shows a dash instead of a zero equivalent when nothing was priced', async () => {
    await subscriptionUsage.refresh();
    expect(document.querySelector('#oauthKimiCard .oauth-usage-value')!.textContent).toBe('—');
  });

  it('is idempotent across repeat reads and tile rebuilds', async () => {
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

  it('paints nothing when the record is unavailable or the read fails', async () => {
    request.mockImplementation(async () => ({ source: 'local_record', status: 'unavailable' }));
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-usage')).toBeNull();
    expect(document.querySelector('.oauth-subscription-usage')).toBeNull();
    request.mockImplementation(async () => { throw new Error('offline'); });
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-usage')).toBeNull();
  });

  it('retires its presentation when the panel read session aborts', async () => {
    await subscriptionUsage.refresh();
    expect(document.querySelector('.oauth-usage')).not.toBeNull();
    session.scope.abort();
    expect(document.querySelector('.oauth-usage')).toBeNull();
    expect(document.querySelector('.oauth-subscription-usage')).toBeNull();
  });
});
