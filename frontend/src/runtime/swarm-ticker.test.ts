// @vitest-environment jsdom
/** Unit specs for streaming_swarm_panel.js `_swTimerTicker` stale-node shutdown. */
import { afterEach, describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: string): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{ cwd(): string }>('node:process');

const swarmSource = readFileSync(
  resolve(cwd(), 'frontend/src/runtime/sections/ui/streaming_swarm_panel.js'),
  'utf8',
);

const BASE_NOW = 1_800_000_000_000;
const STALE_MS = 30 * 60 * 1000;

afterEach(() => {
  document.body.innerHTML = '';
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function createSwarmTickerHarness() {
  const runtimeScope: Record<string, unknown> = {};
  const createSwarmReconciliationScheduler = () => ({
    demand: vi.fn(),
    dispose: vi.fn(),
  });
  const SWARM_RECONCILIATION_POLICY = { intervalMs: 20_000, fastMs: 2_500 };

  const factory = new Function(
    'window', 'document', 'runtimeScope', 'createSwarmReconciliationScheduler',
    'SWARM_RECONCILIATION_POLICY',
    `${swarmSource}
    return { _tickSwarmTimers, _swEnsureTicker, _swStopTimerTicker, _swResumeTimerTicker, _SW_STALE_MS };`,
  );

  const api = factory(
    window, document, runtimeScope, createSwarmReconciliationScheduler,
    SWARM_RECONCILIATION_POLICY,
  ) as {
    _tickSwarmTimers(): void;
    _swEnsureTicker(): void;
    _swStopTimerTicker(): void;
    _swResumeTimerTicker(): void;
    _SW_STALE_MS: number;
  };

  return { api, runtimeScope };
}

describe('streaming_swarm_panel _swTimerTicker', () => {
  it('stops and nulls _swTimerTicker when all [data-sw-start] nodes are stale', () => {
    vi.useFakeTimers({ now: BASE_NOW, toFake: ['Date', 'setInterval', 'clearInterval'] });
    const { api, runtimeScope } = createSwarmTickerHarness();
    const staleStart = BASE_NOW - STALE_MS - 1_000;
    document.body.innerHTML = `<div class="sw-panel"><span class="sw-header-timer" data-sw-start="${staleStart}">frozen</span></div>`;

    api._swEnsureTicker();
    expect(runtimeScope._swTimerTicker).not.toBeNull();
    expect(vi.getTimerCount()).toBe(1);

    vi.advanceTimersByTime(1_000);
    expect(runtimeScope._swTimerTicker).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
    expect(document.querySelector('.sw-header-timer')?.textContent).toBe('frozen');
  });

  it('stops and nulls _swTimerTicker when all [data-sw-start] nodes are invalid or unparseable', () => {
    vi.useFakeTimers({ now: BASE_NOW, toFake: ['Date', 'setInterval', 'clearInterval'] });
    const { api, runtimeScope } = createSwarmTickerHarness();
    document.body.innerHTML = `
      <div class="sw-panel">
        <span data-sw-start="">a</span>
        <span data-sw-start="not-a-number">b</span>
        <span data-sw-start="0">c</span>
        <span data-sw-start="-100">d</span>
        <span data-sw-start="Infinity">e</span>
      </div>
    `;

    api._swEnsureTicker();
    expect(vi.getTimerCount()).toBe(1);

    vi.advanceTimersByTime(1_000);
    expect(runtimeScope._swTimerTicker).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
  });

  it('keeps ticking while a fresh node exists, stops once it goes stale, and restarts cleanly for a new fresh node', () => {
    vi.useFakeTimers({ now: BASE_NOW, toFake: ['Date', 'setInterval', 'clearInterval'] });
    const { api, runtimeScope } = createSwarmTickerHarness();
    const staleStart = BASE_NOW - STALE_MS - 5_000;
    const freshStart = BASE_NOW - STALE_MS + 2_000;
    document.body.innerHTML = `
      <div class="sw-panel">
        <span id="stale" data-sw-start="${staleStart}">old</span>
        <span id="fresh" data-sw-start="${freshStart}">0s</span>
      </div>
    `;

    api._swEnsureTicker();
    vi.advanceTimersByTime(1_000);
    expect(runtimeScope._swTimerTicker).not.toBeNull();
    expect(document.getElementById('stale')?.textContent).toBe('old');
    expect(document.getElementById('fresh')?.textContent).toBe('29m59s');

    // Resume while only stale nodes remain after advancing past _SW_STALE_MS.
    vi.advanceTimersByTime(2_000);
    expect(runtimeScope._swTimerTicker).toBeNull();
    expect(vi.getTimerCount()).toBe(0);

    api._swResumeTimerTicker();
    expect(runtimeScope._swTimerTicker).toBeNull();
    expect(vi.getTimerCount()).toBe(0);

    // Mount a brand-new fresh node and resume/ensure cleanly.
    const nextNow = Date.now();
    const nextEl = document.createElement('span');
    nextEl.id = 'next';
    nextEl.setAttribute('data-sw-start', String(nextNow - 4_000));
    document.querySelector('.sw-panel')!.appendChild(nextEl);

    api._swResumeTimerTicker();
    expect(runtimeScope._swTimerTicker).not.toBeNull();
    vi.advanceTimersByTime(1_000);
    expect(nextEl.textContent).toBe('5s');
    api._swStopTimerTicker();
    expect(vi.getTimerCount()).toBe(0);
  });
});
