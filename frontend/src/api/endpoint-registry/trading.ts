/** trading endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, EndpointOptions, JsonObject } from './contracts';

export interface TradingHolding {
  id: string;
  version: string;
  symbol: string;
  asset_name: string;
  shares: number;
  buy_price: number;
  buy_date: string;
  note: string;
}

export interface TradingHoldingInput {
  symbol: string;
  asset_name: string;
  shares: number;
  buy_price: number;
  buy_date: string;
  note: string;
}

export type TradingHoldingEdit = Omit<TradingHoldingInput, 'symbol' | 'asset_name'>;

export interface TradingHoldingClearSelection {
  holding_id: string;
  expected_version: string;
}

interface TradingHoldingClearResult {
  deleted: number;
  conflicts: Array<{holding_id: string; reason: 'missing' | 'version_changed'}>;
}

export interface TradingPortfolio {
  holdings: TradingHolding[];
  available_cash: number;
  cash_version: string;
}

export interface TradingTransaction {
  id: string;
  symbol: string;
  asset_name: string;
  type: string;
  shares: number;
  price: number;
  amount: number;
  note: string;
  tx_date: string;
  created_at: number;
}

export interface TradingCash {
  cash: number;
  version: string;
}

export interface TradingMarketObservation {
  date: string;
  nav: number | null;
  open: number | null;
  acc_nav: number | null;
  change_pct: number | null;
}

export interface TradingProviderMarketHistory {
  code: string;
  market: TradingAssetMatch['market'];
  source: 'eastmoney';
  price_basis: 'unadjusted_close' | 'published_nav';
  history: TradingMarketObservation[];
}

export interface TradingMarketHistory {
  code: string;
  source: 'retained_archive';
  history: TradingMarketObservation[];
}

interface TradingActiveReplayJob {
  run_id: string;
  status: 'queued' | 'running';
  created_at_ms: number;
}

export interface TradingReplayJob {
  run_id: string;
  status: 'queued' | 'running' | 'complete' | 'failed' | 'cancelled';
  cancel_requested: boolean;
  report_available?: boolean;
}

interface TradingPriceSnapshotProgress {
  snapshot_id: string;
  status: 'pending' | 'ready';
  start_date: string;
  end_date: string;
  assets: Array<{symbol: string; bar_count: number | null}>;
}

interface TradingStrategyRecord {
  id: string;
  name: string;
  type: string;
  logic: string;
  scenario: string;
  status: string;
  source: string;
  created_at: string;
}

interface TradingStrategyPerformance {
  win_rate: number | null;
  avg_return: number | null;
  best_return: number | null;
  worst_return: number | null;
  total_uses: number;
  recent: Array<{return_pct: number | null; source: string; date: string}>;
}

interface TradingStrategyArchive {
  strategies: TradingStrategyRecord[];
  performance: Record<string, TradingStrategyPerformance>;
  aggregate: {
    total_strategies: number;
    active_count: number;
    with_performance_data: number;
    avg_win_rate: number | null;
  };
  type_labels: Record<string, string>;
}

interface TradingCoverage {
  source: 'retained_archive';
  date_range: {start: string; end: string};
  prices: Record<string, {count: number; first: string | null; last: string | null}>;
  indices: Record<string, {count: number}>;
  macro: Record<string, {count: number}>;
  intel: {
    total_items: number;
    dates_covered: number;
    total_days: number;
    coverage_pct: number;
    avg_items_per_day: number;
  };
}

export interface TradingAssetMatch {
  code: string;
  name: string;
  type: string;
  market: 'SH' | 'SZ' | 'fund';
}

interface TradingAssetSearch {
  results: TradingAssetMatch[];
  unavailable_sources: ('listed' | 'funds')[];
}

interface TradingSimIdentity {
  session_id: string;
  status: string;
  start_date: string;
  end_date: string;
  initial_capital: number;
}

interface TradingSimSummary {
  session: TradingSimIdentity;
  created_at: string;
  strategy: string;
  config: JsonObject;
  metrics: JsonObject;
  benchmark: JsonObject;
}

interface TradingSimStats {
  session: TradingSimIdentity;
  total_pnl: number;
  total_fees: number;
  total_trades: number;
  trade_count: number;
  winning_trades: number;
  metrics: JsonObject;
  benchmark: JsonObject;
}

interface TradingSimJournalEntry {
  id: string;
  session_id: string;
  sim_date: string;
  entry_type: string;
  action: string;
  symbol: string;
  amount: number;
  reasoning: string;
  signals: JsonObject;
  confidence: number;
  created_at: string;
}

export interface TradingReplayStatus {
  run_id: string;
  status: 'running' | 'complete' | 'cancelled';
}

interface TradingReplayBenchmark {
  run_id: string;
  index_id: string;
  index_name: string;
  source: 'retained_archive';
  benchmark_return_pct: number | null;
  replay_return_pct: number | null;
  alpha_pct: number | null;
  curve: Array<{date: string; equity: number; index_close: number; index_equity: number | null}>;
}

export interface TradingReplayPerformance {
  run_id: string;
  status: 'complete' | 'cancelled';
  first_equity: number | null;
  final_equity: number | null;
  total_return_pct: number | null;
  drawdown: {
    percent: number;
    peak_date: string;
    trough_date: string;
    periods_to_trough: number;
  } | null;
  risk?: {
    annualized_return_pct: number | null;
    annualized_volatility_pct: number;
    sharpe_ratio: number;
    sortino_ratio: number;
    calmar_ratio: number | null;
    profit_factor: number | null;
    win_rate_pct: number;
  } | null;
  total_fees: number;
  closed_trades: number;
  winning_trades: number;
  equity_curve: {date: string; equity: number; cash: number}[];
}

export interface TradingReplayDay {
  run_id: string;
  date: string;
  request_id: string;
  status: 'running' | 'complete';
  report: JsonObject;
}

export function createTradingEndpoints(ports: EndpointPorts) {
  const { request, _resolve } = ports;
  const _TRADING_BASE = '/api/v4/trading';
  const trading = {
    base: () => _resolve(_TRADING_BASE),
    holdings: (signal?: AbortSignal) => request<TradingPortfolio>(
      `${_TRADING_BASE}/holdings`, {method: 'GET', parse: 'json', signal},
    ),
    addHolding: (input: TradingHoldingInput, key: string, signal?: AbortSignal) => request<{holding_id: string}>(
      `${_TRADING_BASE}/holdings`,
      {method: 'POST', json: input, headers: {'Idempotency-Key': key}, parse: 'json', signal},
    ),
    editHolding: (holdingId: string, input: TradingHoldingEdit, version: string, key: string, signal?: AbortSignal) => request<{holding_id: string}>(
      `${_TRADING_BASE}/holdings/${encodeURIComponent(holdingId)}`,
      {method: 'PUT', json: {...input, expected_version: version}, headers: {'Idempotency-Key': key}, parse: 'json', signal},
    ),
    removeHolding: (holdingId: string, version: string, key: string, signal?: AbortSignal) => request<{holding_id: string}>(
      `${_TRADING_BASE}/holdings/${encodeURIComponent(holdingId)}?expected_version=${encodeURIComponent(version)}`,
      {method: 'DELETE', headers: {'Idempotency-Key': key}, parse: 'json', signal},
    ),
    clearHoldings: (holdings: TradingHoldingClearSelection[] | null, key: string, signal?: AbortSignal) =>
      request<TradingHoldingClearResult>(`${_TRADING_BASE}/holdings/all`, {
        method: 'DELETE', headers: {'Idempotency-Key': key}, parse: 'json', signal,
        ...(holdings === null ? {} : {json: {holdings}}),
      }),
    cash: (signal?: AbortSignal) => request<TradingCash>(
      `${_TRADING_BASE}/cash`, {method: 'GET', parse: 'json', signal},
    ),
    setCash: (amount: string, expectedVersion: string, signal?: AbortSignal) => request<TradingCash>(
      `${_TRADING_BASE}/cash`,
      {method: 'POST', json: {amount, expected_version: expectedVersion}, parse: 'json', signal},
    ),
    transactions: (signal?: AbortSignal) => request<{transactions: TradingTransaction[]}>(
      `${_TRADING_BASE}/transactions`, {method: 'GET', parse: 'json', signal},
    ),
    searchAssets: (term: string, signal?: AbortSignal) => request<TradingAssetSearch>(
      `${_TRADING_BASE}/search?${new URLSearchParams({q: term})}`,
      {method: 'GET', parse: 'json', signal},
    ),
    providerMarketHistory: (
      code: string, market: TradingAssetMatch['market'], start: string, end: string, signal?: AbortSignal,
    ) => {
      const query = new URLSearchParams({code, market, start_date: start, end_date: end});
      return request<TradingProviderMarketHistory>(`${_TRADING_BASE}/market/history?${query}`, {
        method: 'GET', parse: 'json', signal,
      });
    },
    marketHistory: (code: string, start: string, end: string, signal?: AbortSignal) => {
      const query = new URLSearchParams({code});
      if (start) query.set('start_date', start);
      if (end) query.set('end_date', end);
      return request<TradingMarketHistory>(`${_TRADING_BASE}/nav_history?${query}`, {
        method: 'GET', parse: 'json', signal,
      });
    },
    startReplay: (scenario: JsonObject, signal?: AbortSignal) => request<TradingReplayJob>(
      `${_TRADING_BASE}/replays`, {method: 'POST', json: scenario, parse: 'json', signal},
    ),
    acquirePriceSnapshot: (plan: JsonObject, signal?: AbortSignal) => request<TradingPriceSnapshotProgress>(
      `${_TRADING_BASE}/sim/fetch-data`, {method: 'POST', json: plan, parse: 'json', signal},
    ),
    activeReplayJobs: (signal?: AbortSignal) => request<{jobs: TradingActiveReplayJob[]}>(
      `${_TRADING_BASE}/replay-jobs`, {method: 'GET', parse: 'json', signal},
    ),
    replayJob: (runId: string, signal?: AbortSignal) => request<TradingReplayJob>(
      `${_TRADING_BASE}/replay-jobs/${encodeURIComponent(runId)}`, {method: 'GET', parse: 'json', signal},
    ),
    cancelReplay: (runId: string, signal?: AbortSignal) => request<TradingReplayJob>(
      `${_TRADING_BASE}/replay-jobs/${encodeURIComponent(runId)}/cancel`, {method: 'POST', parse: 'json', signal},
    ),
    strategyArchive: (signal?: AbortSignal) => request<TradingStrategyArchive>(
      `${_TRADING_BASE}/sim/strategies`, {method: 'GET', parse: 'json', signal},
    ),
    simulationCoverage: (symbols: string, start: string, end: string, signal?: AbortSignal) => {
      const query = new URLSearchParams({symbols, start_date: start, end_date: end});
      return request<TradingCoverage>(`${_TRADING_BASE}/sim/coverage?${query}`, {method: 'GET', parse: 'json', signal});
    },
    simulationSessions: (signal?: AbortSignal) => request<{sessions: TradingSimSummary[]}>(
      `${_TRADING_BASE}/sim/sessions`, {method: 'GET', parse: 'json', signal},
    ),
    simulationSession: (sessionId: string, signal?: AbortSignal) => request<TradingSimStats>(
      `${_TRADING_BASE}/sim/session/${encodeURIComponent(sessionId)}`, {method: 'GET', parse: 'json', signal},
    ),
    simulationJournal: (sessionId: string, signal?: AbortSignal) => request<{journal: TradingSimJournalEntry[]}>(
      `${_TRADING_BASE}/sim/journal/${encodeURIComponent(sessionId)}`, {method: 'GET', parse: 'json', signal},
    ),
    replayStatus: (runId: string, signal?: AbortSignal) => request<TradingReplayStatus>(
      `${_TRADING_BASE}/replays/${encodeURIComponent(runId)}`, {method: 'GET', parse: 'json', signal},
    ),
    replayPerformance: (runId: string, signal?: AbortSignal) => request<TradingReplayPerformance>(
      `${_TRADING_BASE}/replays/${encodeURIComponent(runId)}/performance`, {method: 'GET', parse: 'json', signal},
    ),
    replayBenchmark: (runId: string, signal?: AbortSignal) => request<TradingReplayBenchmark>(
      `${_TRADING_BASE}/replays/${encodeURIComponent(runId)}/benchmark`, {method: 'GET', parse: 'json', signal},
    ),
    replayDay: (runId: string, date: string, signal?: AbortSignal) => request<TradingReplayDay>(
      `${_TRADING_BASE}/replays/${encodeURIComponent(runId)}/days/${encodeURIComponent(date)}`,
      {method: 'GET', parse: 'json', signal},
    ),
    call: (path: string, opts: EndpointOptions = {}) => {
      return request<JsonObject>(_TRADING_BASE + path, {
        method: opts.method || 'GET',
        headers: Object.assign({ 'Content-Type': 'application/json' }, opts.headers || {}),
        body: opts.body,
        timeout: opts.timeout,
        signal: opts.signal,
        parse: 'json',
      });
    },
    // Raw Response for streaming / progress-poll endpoints. Caller pipes
    // resp.body.getReader() (SSE) or reads resp.json() and branches on
    // resp.status itself. timeout defaults to 0 (no client-side abort).
    raw: (path: string, opts?: EndpointOptions) => {
      opts = opts || {};
      return request<Response | null>(_TRADING_BASE + path, {
        method: opts.method || 'GET',
        headers: Object.assign({ 'Content-Type': 'application/json' }, opts.headers || {}),
        body: opts.body,
        timeout: opts.timeout === undefined ? 0 : opts.timeout,
        signal: opts.signal,
        parse: 'response',
      });
    },
  };
  return trading;
}
