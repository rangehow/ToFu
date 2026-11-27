// @vitest-environment jsdom
/** Isolated synthetic office snapshot journey through the real studio and HTTP facade. */
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { t } from '../../i18n';
import { mountWorld, type WorldShell } from './app';
import { createWorldLive, type PushPort, type WorldLive } from './live';

vi.mock('./office', () => ({ createOffice: () => ({ element: document.createElement('div'), update() {}, walk() {}, select() {},
  restoreFocus() {}, resize() {}, setInsets() {}, destroy() {}, documentCounts: () => ({ reports: 0, deliverables: 0 }) }) }));
const snapshot = { contract: 'tofu.office-facts/v1', streamId: 'synthetic-boot', seq: 0,
  coverage: { busy: 'complete', reports: 'complete', decisions: 'complete', boards: 'complete' }, facts: [] };
const answer = (data: unknown, status = 200) => new Response(JSON.stringify(status === 200 ? { meta: {}, data } : {}),
  { status, headers: { 'content-type': 'application/json' } });
const frames: FrameRequestCallback[] = [];
const shell: WorldShell = { openConversation() {}, openQuestion() {}, downloadUrl: () => '', answerPorts: () => undefined,
  confirmDefault: async () => {}, dock() {}, classic() {}, push: null };
function other(path: string) {
  if (path === '/api/v4/folders') return answer({ items: [{ id: 'a', name: 'Synthetic', projectPath: '/synthetic', projectPaths: ['/synthetic'] }] });
  if (path === '/api/v4/project/coordination') return answer({ projectPath: '/synthetic', conversationId: 'synthetic-lead', revision: 1, availability: 'available' });
  if (path === '/api/v4/project/coordination/conversations') return answer({ conversations: [], nextCursor: null, coverage: 'complete' });
  if (path === '/api/v4/project/coordination/assignments') return answer({ assignments: [], olderCursor: null, newerCursor: null });
  if (path === '/api/v4/project/coordination/progress') return answer(null);
  if (path === '/api/v4/project/coordination/reports') return answer(null);
  return answer(null, 404);
}
const drain = async () => { for (let i = 0; i < 40; i++) { await Promise.resolve(); for (const f of frames.splice(0)) f(0); } };
function mount(push: PushPort | null = null) {
  const root = document.createElement('div'); document.body.append(root);
  let live!: WorldLive;
  const page = mountWorld(root, { ...shell, push }, { live: onChange => (live = createWorldLive(onChange, push)) });
  return { root, page, get live() { return live; } };
}
beforeEach(() => { vi.useFakeTimers(); frames.length = 0;
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { frames.push(callback); return frames.length; });
  vi.stubGlobal('cancelAnimationFrame', () => {});
});
afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); document.body.replaceChildren(); });

it('allows keyboard cancellation of a stranded first snapshot and fences its late reply after retry', async () => {
  let reads = 0, oldResolve!: (reply: Response) => void, newResolve!: (reply: Response) => void;
  const signals: AbortSignal[] = [];
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path !== '/api/v4/router/office') return Promise.resolve(other(path));
    signals.push(init.signal!); reads++;
    return new Promise<Response>(resolve => { if (reads === 1) oldResolve = resolve; else newResolve = resolve; }); // ignores abort
  }));
  const { root, page, live } = mount();
  try {
    await drain();
    const cancel = root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!;
    expect(cancel).not.toBeNull();
    expect(cancel.textContent).toBe(t('common.cancel'));
    expect(cancel.tabIndex).toBe(0);
    expect(cancel.closest('[aria-hidden="true"]')).toBeNull();
    expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('true');
    cancel.focus(); cancel.click(); await drain();
    expect(signals[0].aborted).toBe(true);
    expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('false');
    expect(root.querySelector('[data-office-facts-status]')?.textContent).toContain(t('err.k.aborted.chip'));
    expect(live.state.facts).toBeNull();
    const retry = root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!;
    expect(retry.textContent).toBe(t('world.brief.retry'));
    expect(document.activeElement).toBe(retry);
    retry.click(); await drain(); expect(reads).toBe(2);
    oldResolve(answer({ ...snapshot, facts: [{ fact: 'busy', key: 'old', conversationId: 'old' }] }));
    await drain(); expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('true');
    newResolve(answer(snapshot)); await drain();
    expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('false');
    expect(live.state.facts?.facts.has('old')).toBe(false);
    expect(root.querySelector('[data-office-facts-action]')).toBeNull();
    console.info('synthetic-facts-manual', JSON.stringify({ requests: reads, firstAborted: signals[0].aborted, busy: root.querySelector('.w-stage')?.getAttribute('aria-busy') }));
  } finally { page.dispose(); oldResolve?.(answer(snapshot)); newResolve?.(answer(snapshot)); }
});

it('continues a legitimate 20 second read without cancelling and removes the action after success', async () => {
  let signal!: AbortSignal;
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path !== '/api/v4/router/office') return Promise.resolve(other(path));
    signal = init.signal!;
    return new Promise<Response>(resolve => setTimeout(() => resolve(answer(snapshot)), 20_000));
  }));
  const { root, page } = mount();
  try {
    await vi.advanceTimersByTimeAsync(19_999); await drain();
    expect(signal.aborted).toBe(false);
    expect(root.querySelector('[data-office-facts-action]')?.textContent).toBe(t('common.cancel'));
    expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('true');
    await vi.advanceTimersByTimeAsync(1); await drain();
    expect(signal.aborted).toBe(false);
    expect(root.querySelector('.w-stage')?.getAttribute('aria-busy')).toBe('false');
    expect(root.querySelector('[data-office-facts-action]')).toBeNull();
  } finally { page.dispose(); }
});

it.each([401, 403, 500])('shows HTTP %s rather than silently treating a failed snapshot as success', async status => {
  let reads = 0;
  vi.stubGlobal('fetch', vi.fn((url: string) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path !== '/api/v4/router/office') return Promise.resolve(other(path));
    reads++; return Promise.resolve(reads === 1 ? answer(null, status) : answer(snapshot));
  }));
  const { root, page } = mount();
  try {
    await drain();
    expect(root.querySelector('[data-office-facts-status]')?.textContent).toContain(`HTTP ${status}`);
    const retry = root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!;
    expect(retry.textContent).toBe(t('world.brief.retry'));
    retry.click(); await drain();
    expect(reads).toBe(2);
    expect(root.querySelector('[data-office-facts-action]')).toBeNull();
  } finally { page.dispose(); }
});


it('marks a same-mount snapshot as updating, keeps it when cancelled, and accepts only the retried generation', async () => {
  let reconnect!: () => void, oldResolve!: (response: Response) => void;
  const push: PushPort = { subscribe: () => () => {}, connected: () => true,
    onReconnect: callback => { reconnect = callback; return () => {}; } };
  let reads = 0;
  const first = { ...snapshot, facts: [{ fact: 'busy', key: 'same-owner', conversationId: 'synthetic-lead' }] };
  vi.stubGlobal('fetch', vi.fn((url: string) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path !== '/api/v4/router/office') return Promise.resolve(other(path));
    reads++;
    if (reads === 1) return Promise.resolve(answer(first));
    if (reads === 2) return new Promise<Response>(resolve => { oldResolve = resolve; });
    return Promise.resolve(answer({ ...snapshot, seq: 1 }));
  }));
  const { root, page, live } = mount(push);
  try {
    await drain(); expect(live.state.facts?.facts.has('same-owner')).toBe(true);
    reconnect(); await drain();
    expect(live.state.facts?.facts.has('same-owner')).toBe(true);
    expect(root.querySelector('[data-office-facts-status]')?.textContent).toContain(t('projectCoordination.loading'));
    root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!.click(); await drain();
    expect(live.state.facts?.facts.has('same-owner')).toBe(true);
    expect(root.querySelector('[data-office-facts-status]')?.textContent).toContain(t('err.k.aborted.chip'));
    root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!.click(); await drain();
    expect(reads).toBe(3);
    expect(live.state.facts?.facts.has('same-owner')).toBe(false);
    oldResolve(answer({ ...snapshot, facts: [{ fact: 'busy', key: 'obsolete', conversationId: 'synthetic-lead' }] }));
    await drain();
    expect(live.state.facts?.facts.has('obsolete')).toBe(false);
    expect(root.querySelector('[data-office-facts-action]')).toBeNull();
  } finally { page.dispose(); oldResolve?.(answer(snapshot)); }
});

it('lets reconnect restart a user-cancelled first snapshot without accepting its old response', async () => {
  let reconnect!: () => void, oldResolve!: (response: Response) => void;
  const push: PushPort = { subscribe: () => () => {}, connected: () => true,
    onReconnect: callback => { reconnect = callback; return () => {}; } };
  let reads = 0;
  vi.stubGlobal('fetch', vi.fn((url: string) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path !== '/api/v4/router/office') return Promise.resolve(other(path));
    return ++reads === 1 ? new Promise<Response>(resolve => { oldResolve = resolve; }) : Promise.resolve(answer(snapshot));
  }));
  const { root, page, live } = mount(push);
  try {
    await drain(); root.querySelector<HTMLButtonElement>('[data-office-facts-action]')!.click(); await drain();
    expect(live.state.factsStatus).toBe('cancelled');
    reconnect(); await drain();
    expect(reads).toBe(2);
    expect(live.state.factsStatus).toBe('ready');
    oldResolve(answer({ ...snapshot, facts: [{ fact: 'busy', key: 'obsolete', conversationId: 'synthetic-lead' }] }));
    await drain(); expect(live.state.facts?.facts.has('obsolete')).toBe(false);
  } finally { page.dispose(); oldResolve?.(answer(snapshot)); }
});
