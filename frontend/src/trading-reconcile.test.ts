// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: 'utf8'): string;
}>('node:fs');
const { cwd } = await vi.importActual<{
  cwd(): string;
}>('node:process');

const root = cwd();
const tradingCss = readFileSync(
  `${root}/plugins/tofu-trading/tofu_trading/static/trading.css`,
  'utf8',
);
const bridgeCss = readFileSync(
  `${root}/plugins/tofu-trading/tofu_trading/static/theme-bridge.css`,
  'utf8',
);
const reconcileJs = readFileSync(
  `${root}/plugins/tofu-trading/tofu_trading/static/js/trading/reconcile.js`,
  'utf8',
);

describe('trading plugin theme unification and real-time reconcile UI', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    delete (window as unknown as Record<string, unknown>).TradingApp;
  });

  it('eliminates isolated dark-only hex/rgba palette literals from trading.css', () => {
    expect(tradingCss.length).toBeGreaterThan(1000);
    const hexOrRgba = tradingCss.match(/#[0-9a-fA-F]{3,8}|rgba\(/g) ?? [];
    expect(hexOrRgba).toEqual([]);

    expect(bridgeCss).toContain('[data-theme="tofu"]');
    expect(bridgeCss).toContain('[data-theme="light"]');
    expect(bridgeCss).toContain('[data-theme="dark"]');
    expect(bridgeCss).toContain('--bg-primary:');
    expect(bridgeCss).toContain('--text-primary:');
    expect(bridgeCss).toContain('--border-color:');
  });

  it('renders drift table, inline fill capture (no window.prompt), and adoption ledger', async () => {
    document.body.innerHTML = `
      <div id="toastContainer"></div>
      <div id="recSummaryStrip"></div>
      <div id="recAdoptionBody"></div>
      <div id="recPlanBody"></div>
      <div id="recDriftBody"></div>
      <form id="recTargetForm" style="display:none">
        <input id="recTargetSymbol"><input id="recTargetName">
        <input id="recTargetWeight"><input id="recTargetRationale">
        <input id="recTargetApproved" type="checkbox" checked>
      </form>
      <div id="recTargetBody"></div>
      <div id="recHistoryBody"></div>
    `;

    const apiCalls: Array<{ path: string; opts: unknown }> = [];
    const api = vi.fn().mockImplementation(async (reqPath: string, opts: unknown = {}) => {
      apiCalls.push({ path: reqPath, opts });
      if (reqPath === '/reconcile/plan') {
        return {
          plan_date: '2026-12-15',
          total_equity: 50000,
          cash: 28000,
          holdings_value: 22000,
          approved_weight_sum: 50,
          implied_cash_weight: 50,
          actual_cash_weight: 56,
          cash_drift_pct: -6,
          is_estimate: true,
          estimate_note: '估算（基于已登记持仓净值）',
          actions: [
            {
              symbol: '510300',
              asset_name: '沪深300ETF',
              side: 'sell',
              shares: 2500,
              amount: 10000,
              price: 4.0,
              current_weight_pct: 40,
              target_weight_pct: 20,
              drift_pct: -20,
              reason: '高于目标 20%',
            },
          ],
          skipped: [
            { symbol: '513100', gate: 'deadband', note: '偏离在免交易带内' },
          ],
          positions: [
            {
              symbol: '510300',
              asset_name: '沪深300ETF',
              shares: 5000,
              price: 4.0,
              market_value: 20000,
              current_weight_pct: 40,
              target_weight_pct: 20,
              drift_pct: -20,
              approved_target: true,
              status: 'overweight',
            },
          ],
        };
      }
      if (reqPath === '/reconcile/target') {
        return {
          targets: [
            { symbol: '510300', asset_name: '沪深300ETF', target_weight: 20, rationale: '核心宽基', approved: true },
            { symbol: '513100', asset_name: '纳指ETF', target_weight: 30, rationale: 'AI 提议', approved: false },
          ],
          approved_weight_sum: 20,
          implied_cash_weight: 80,
          pending_count: 1,
        };
      }
      if (reqPath === '/reconcile/adoption') {
        return {
          total: 2,
          done: 1,
          skipped: 1,
          pending: 0,
          expired: 0,
          follow_through_rate: 50,
          avg_slippage_bps: 12.5,
          recent: [
            {
              plan_date: '2026-12-14',
              symbol: '510300',
              side: 'buy',
              status: 'done',
              advised_price: 4.0,
              actual_price: 4.005,
              slippage_bps: 12.5,
            },
          ],
        };
      }
      if (reqPath.includes('/reconcile/action/2026-12-15/510300/status')) {
        return {
          action: { status: 'done', actual_price: 4.01, actual_shares: 2500, slippage_bps: -25 },
          adoption: { total: 3, done: 2, skipped: 1, follow_through_rate: 66.7, avg_slippage_bps: -6.25, recent: [] },
        };
      }
      return {};
    });

    const app: Record<string, unknown> = {
      _$: (id: string) => document.getElementById(id),
      api,
      toast: vi.fn(),
      fmtNum: (n: number, d = 2) => Number(n).toFixed(d),
      escHtml: (s: string) => String(s ?? ''),
    };
    (window as unknown as Record<string, unknown>).TradingApp = app;

    // Execute IIFE cleanly against our JSDOM TradingApp namespace
    new Function(reconcileJs)();

    await (app.loadReconcilePage as () => Promise<unknown>)();

    expect(document.querySelector('#recDriftTable')?.textContent).toContain('510300');
    expect(document.querySelector('#recDriftTable')?.textContent).toContain('超配');
    expect(document.querySelector('#recSummaryStrip')?.textContent).toContain('50000.00');
    expect(document.querySelector('#recHistoryBody')?.textContent).toContain('+12.5 bps');

    // Open inline fill capture form & submit real fill numbers without window.prompt
    const promptSpy = vi.spyOn(window, 'prompt').mockImplementation(() => {
      throw new Error('window.prompt must not be used');
    });
    (app.openFillCapture as (sym: string) => void)('510300');
    const form = document.querySelector<HTMLFormElement>('.rec-fill-form');
    expect(form).not.toBeNull();
    (form!.elements.namedItem('actual_price') as HTMLInputElement).value = '4.01';
    (form!.elements.namedItem('actual_shares') as HTMLInputElement).value = '2500';
    await (app.submitFillCapture as (ev: Event, d: string, s: string) => Promise<unknown>)(
      { preventDefault: () => {}, target: form } as unknown as Event,
      '2026-12-15',
      '510300',
    );
    promptSpy.mockRestore();

    const postCall = apiCalls.find(c => c.path === '/reconcile/action/2026-12-15/510300/status');
    expect(postCall).toBeDefined();
    expect(postCall!.opts).toMatchObject({
      method: 'POST',
      body: expect.objectContaining({
        status: 'done',
        side: 'sell',
        actual_price: 4.01,
        actual_shares: 2500,
      }),
    });

    // Cycle host theme cleanly
    document.documentElement.setAttribute('data-theme', 'tofu');
    (app.cycleTheme as () => void)();
    expect(document.documentElement.getAttribute('data-theme')).toBe('light');
    (app.cycleTheme as () => void)();
    expect(document.documentElement.getAttribute('data-theme')).toBe('dark');
  });
});
