// @vitest-environment jsdom
/** What the office shows while its first reads answer: the real WorldLive, endpoint facade and transport, with
 * only fetch and the painted scene simulated. A cold office facts baseline answers when the server's first pass
 * ends; until then the world says it is loading instead of passing an empty or provisional floor off as truth. */
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import stream from '../../../../tests/fixtures/office_facts/stream_v1.json';
import { t } from '../../i18n';
import { mountWorld, type WorldShell } from './app';
import { createWorldLive, type WorldLive } from './live';
import { LEAD, PROJECT, RUNNER, memberRunning, teamPage } from './testing/recorded';

const officeMock = vi.hoisted(() => ({
  last: null as null | {
    element: HTMLDivElement;
    resize: ReturnType<typeof vi.fn>;
    setInsets: ReturnType<typeof vi.fn>;
  },
}));

vi.mock('./office', () => ({
  createOffice: () => {
    const element = document.createElement('div');
    const resize = vi.fn();
    const setInsets = vi.fn();
    officeMock.last = { element, resize, setInsets };
    return {
      element, update: () => {}, walk: () => {}, select: () => {}, restoreFocus: () => {},
      resize, setInsets, destroy: () => {}, documentCounts: () => ({ reports: 0, deliverables: 0 }),
    };
  },
}));

/** Production's cold office baseline (2026-11-13: 20.2 s and 13.0 s). */
const COLD_OFFICE_READ_MS = 20_000;
const answer = (data: unknown, status = 200) => new Response(JSON.stringify(status === 200 ? { meta: {}, data } : {}),
  { status, headers: { 'content-type': 'application/json' } });
const frames: FrameRequestCallback[] = [];
const SHELL: WorldShell = {
  openConversation() {}, openQuestion() {}, answerPorts: () => undefined, downloadUrl: id => id, confirmDefault: async () => {},
  dock() {}, classic() {}, push: null,
};

beforeEach(() => {
  vi.useFakeTimers();
  frames.length = 0;
  officeMock.last = null;
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => frames.push(callback));
  vi.stubGlobal('cancelAnimationFrame', () => {});
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (path === '/api/v4/folders') {
      return Promise.resolve(answer({ items: [{ id: 'f', name: 'tofu', projectPath: PROJECT, projectPaths: [PROJECT] }] }));
    }
    if (path === '/api/v4/project/coordination') return Promise.resolve(answer({ availability: 'available', conversationId: LEAD }));
    if (path === '/api/v4/project/coordination/conversations') return Promise.resolve(answer(teamPage(memberRunning)));
    if (path !== '/api/v4/router/office') return Promise.resolve(answer(null, 404));
    return new Promise((resolve, reject) => {
      const reply = setTimeout(() => resolve(answer(stream.snapshot)), COLD_OFFICE_READ_MS);
      init.signal!.addEventListener('abort', () => { clearTimeout(reply); reject(init.signal!.reason); }, { once: true });
    });
  }));
});
afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); document.body.replaceChildren(); });

/** Paint the pending frame, then read what the owner sees. */
function shown(root: HTMLElement) {
  for (const paint of frames.splice(0)) paint(0);
  const loading = root.querySelector<HTMLElement>('.w-hud .w-chip[data-tone="loading"]')!;
  const loader = root.querySelector<HTMLElement>('.w-loader')!;
  return {
    busy: root.querySelector('.w-stage')!.getAttribute('aria-busy'),
    loading: loading.hidden ? null : loading.textContent,
    empty: !root.querySelector<HTMLElement>('.w-empty')!.hidden,
    progress: loader.hidden ? null : loader.querySelector('span')!.textContent,
  };
}

it('shows a loading state, never an empty office or an error, until a cold 20 s office read answers', async () => {
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, SHELL);
  const loading = { busy: 'true', loading: t('common.loading'), empty: false };
  expect(shown(root)).toEqual({ ...loading, progress: t('world.loading.progress', { done: 0, total: 1 }) });
  expect(page.office()!.people.size).toBe(0);

  // The team reads answered at once: the floor is filled from them while the office facts are still read, and
  // the loading card counts the five answered team reads against the one step still open.
  await vi.advanceTimersByTimeAsync(1_000);
  const waiting = { ...loading, progress: t('world.loading.progress', { done: 5, total: 6 }) };
  expect(shown(root)).toEqual(waiting);
  expect([...page.office()!.people.keys()].sort()).toEqual([LEAD, RUNNER].sort());
  await vi.advanceTimersByTimeAsync(COLD_OFFICE_READ_MS - 1_001);
  expect(shown(root)).toEqual(waiting);

  await vi.advanceTimersByTimeAsync(1);
  expect(shown(root)).toEqual({ busy: 'false', loading: null, empty: false, progress: null });
  expect([...page.office()!.people.keys()].sort()).toEqual([LEAD, RUNNER].sort());
  page.dispose();
});

it('seats the Global Router as soon as it answers, without waiting for the folder list', async () => {
  const ROUTER = 'coordinator-router';
  const base = fetch as unknown as (url: string, init: RequestInit) => Promise<Response>;
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (path === '/api/v4/router') return Promise.resolve(answer({ availability: 'available', conversationId: ROUTER, projectPath: '/router' }));
    if (path === '/api/v4/folders') return new Promise(resolve => setTimeout(() => resolve(base(url, init)), 10_000));
    if (path === '/api/v4/project/coordination/conversations' && new URL(url, 'http://tofu.invalid').searchParams.get('path') === '/router') {
      return Promise.resolve(answer({ conversations: [{ conversationId: ROUTER, title: 'Router', turnCount: 1, coordinatorId: null, folderId: null }], nextCursor: null, coverage: 'complete' }));
    }
    return base(url, init);
  }));
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, SHELL);
  await vi.advanceTimersByTimeAsync(1_000);
  shown(root);
  expect([...page.office()!.people.keys()]).toEqual([ROUTER]);
  await vi.advanceTimersByTimeAsync(10_000);
  shown(root);
  expect([...page.office()!.people.keys()].sort()).toEqual([LEAD, ROUTER, RUNNER].sort());
  page.dispose();
});

it("never flags the Watchdog for its own open signals: the owner sees '需要关注' only for an item he can act on", async () => {
  // Live shape 2026-11-18: 15 open quota signals, each an alarm fact on the Watchdog's conversation.
  const WATCHDOG = 'coordinator-watchdog';
  const alarms = Array.from({ length: 15 }, (_, index) => ({ fact: 'alarm', key: `alarm:sig${index}`, conversationId: WATCHDOG,
    source: 'watchdog_signal', signalId: `sig${index}` }));
  const base = fetch as unknown as (url: string, init: RequestInit) => Promise<Response>;
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (path === '/api/v4/router/watchdog') {
      return Promise.resolve(answer({ availability: 'available', conversationId: WATCHDOG, projectPath: '/watchdog' }));
    }
    if (path === '/api/v4/router/office') {
      return Promise.resolve(answer({ ...stream.snapshot, facts: [...stream.snapshot.facts, ...alarms] }));
    }
    return base(url, init);
  }));
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, SHELL);
  await vi.advanceTimersByTimeAsync(1_000);
  shown(root);
  const watchdog = page.office()!.people.get(WATCHDOG)!;
  expect(watchdog.role).toBe('watchdog');
  expect(watchdog.emphasis).toBeNull();
  expect(page.office()!.attention.exceptions).toEqual([]);
  expect(root.querySelector<HTMLElement>('.w-hud .w-chip[data-tone="exception"]')!.hidden).toBe(true);
  page.dispose();
});


it('distinguishes failed team discovery from a successful empty office and can retry it', async () => {
  const base = fetch as unknown as (url: string, init: RequestInit) => Promise<Response>;
  let failed = true;
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (failed && (path === '/api/v4/folders' || path === '/api/v4/router' || path === '/api/v4/router/watchdog')) {
      return Promise.resolve(answer(null, 503));
    }
    if (path === '/api/v4/folders') {
      return Promise.resolve(answer({ items: [{ id: 'f', name: 'tofu', projectPath: PROJECT, projectPaths: [PROJECT] }] }));
    }
    if (path === '/api/v4/router' || path === '/api/v4/router/watchdog') return Promise.resolve(answer(null, 404));
    return base(url, init);
  }));
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, SHELL);
  try {
    await vi.advanceTimersByTimeAsync(1_000);
    shown(root);
    expect(root.querySelector<HTMLElement>('.w-empty')!.hidden).toBe(false);
    expect(root.querySelector<HTMLElement>('.w-empty')!.textContent).toContain(t('leadOffice.readFailed'));
    const retry = root.querySelector<HTMLButtonElement>('[data-office-discovery-retry]')!;
    expect(retry).not.toBeNull();
    failed = false;
    retry.click();
    await vi.advanceTimersByTimeAsync(1_000);
    shown(root);
    expect(root.querySelector<HTMLElement>('.w-empty')!.hidden).toBe(true);
    expect([...page.office()!.people.keys()].sort()).toEqual([LEAD, RUNNER].sort());
  } finally { page.dispose(); }
});


it('keeps a valid router team when folder discovery alone fails instead of showing an empty office', async () => {
  const base = fetch as unknown as (url: string, init: RequestInit) => Promise<Response>;
  vi.stubGlobal('fetch', vi.fn((url: string, init: RequestInit) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (path === '/api/v4/folders') return Promise.resolve(answer(null, 503));
    if (path === '/api/v4/router') {
      return Promise.resolve(answer({ availability: 'available', conversationId: 'router-lead', projectPath: '/router' }));
    }
    if (path === '/api/v4/router/watchdog') return Promise.resolve(answer(null, 404));
    return base(url, init);
  }));
  const root = document.createElement('div');
  document.body.append(root);
  let live!: WorldLive;
  const page = mountWorld(root, SHELL, { live: onChange => (live = createWorldLive(onChange, null)) });
  try {
    await vi.advanceTimersByTimeAsync(1_000);
    shown(root);
    expect(live.state.error).toBe('');
    expect(live.state.teams.map(team => team.kind)).toEqual(['router']);
    expect(root.querySelector<HTMLElement>('.w-empty')!.hidden).toBe(true);
    expect(page.office()!.people.has('router-lead')).toBe(true);
  } finally { page.dispose(); }
});

it('shows Studio quick-start actions on a clean empty office and hides them on discovery failure', async () => {
  const activateOffice = vi.fn(async () => {});
  const openPaper = vi.fn();
  const openSubscriptions = vi.fn();
  vi.stubGlobal('fetch', vi.fn((url: string) => {
    const path = new URL(url, 'http://tofu.invalid').pathname;
    if (path === '/api/v4/folders') return Promise.resolve(answer({ items: [] }));
    if (path === '/api/v4/router' || path === '/api/v4/router/watchdog') return Promise.resolve(answer(null, 404));
    return Promise.resolve(answer(null, 404));
  }));
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, { ...SHELL, activateOffice, openPaper, openSubscriptions });
  try {
    await vi.advanceTimersByTimeAsync(1_000);
    shown(root);
    const emptyEl = root.querySelector<HTMLElement>('.w-empty')!;
    const actionsEl = root.querySelector<HTMLElement>('.w-empty-actions')!;
    expect(emptyEl.hidden).toBe(false);
    expect(actionsEl.hidden).toBe(false);
    expect(root.querySelector<HTMLButtonElement>('[data-office-discovery-retry]')!.hidden).toBe(true);
    root.querySelector<HTMLButtonElement>('[data-office-activate]')!.click();
    root.querySelector<HTMLButtonElement>('[data-office-open-paper]')!.click();
    root.querySelector<HTMLButtonElement>('[data-office-connect-subs]')!.click();
    expect(activateOffice).toHaveBeenCalledTimes(1);
    expect(openPaper).toHaveBeenCalledTimes(1);
    expect(openSubscriptions).toHaveBeenCalledTimes(1);
  } finally { page.dispose(); }
});

it('ignores zero-sized ResizeObserver entries without reading layout geometry, resizing, or calling syncInsets', () => {
  let callback: ResizeObserverCallback | null = null;
  vi.stubGlobal('ResizeObserver', class {
    constructor(cb: ResizeObserverCallback) { callback = cb; }
    observe() {}
    unobserve() {}
    disconnect() { callback = null; }
  });
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, SHELL);
  try {
    expect(callback).not.toBeNull();
    const office = officeMock.last!;
    const stage = root.querySelector<HTMLElement>('.w-stage')!;
    const stageRectSpy = vi.spyOn(stage, 'getBoundingClientRect');
    let clientWidthReads = 0;
    let clientHeightReads = 0;
    Object.defineProperty(office.element, 'clientWidth', {
      configurable: true,
      get: () => { clientWidthReads += 1; return 1024; },
    });
    Object.defineProperty(office.element, 'clientHeight', {
      configurable: true,
      get: () => { clientHeightReads += 1; return 768; },
    });
    const deliver = (width: number, height: number) => {
      callback!([{ target: stage, contentRect: { width, height } } as unknown as ResizeObserverEntry], {} as ResizeObserver);
    };

    for (const paint of frames.splice(0)) paint(0);
    office.resize.mockClear();
    office.setInsets.mockClear();

    deliver(1280, 720);
    expect(clientWidthReads).toBe(0);
    expect(clientHeightReads).toBe(0);
    expect(office.resize).toHaveBeenCalledTimes(1);
    expect(office.resize).toHaveBeenCalledWith(1280, 720);
    expect(office.setInsets).toHaveBeenCalledTimes(1);
    expect(frames.length).toBe(1);
    for (const paint of frames.splice(0)) paint(0);

    office.resize.mockClear();
    office.setInsets.mockClear();
    for (const [width, height] of [[0, 0], [100, 0], [0, 100]] as const) {
      deliver(width, height);
    }
    expect(clientWidthReads).toBe(0);
    expect(clientHeightReads).toBe(0);
    expect(office.resize).not.toHaveBeenCalled();
    expect(office.setInsets).not.toHaveBeenCalled();
    expect(stageRectSpy).not.toHaveBeenCalled();
    expect(frames.length).toBe(0);

    deliver(800, 600);
    expect(clientWidthReads).toBe(0);
    expect(clientHeightReads).toBe(0);
    expect(office.resize).toHaveBeenCalledTimes(1);
    expect(office.resize).toHaveBeenCalledWith(800, 600);
    expect(office.setInsets).toHaveBeenCalledTimes(1);
    expect(frames.length).toBe(1);
  } finally { page.dispose(); }
});

it('defers secondary HUD edition-tier fetch while cold office reads are loading and fires once settled', async () => {
  const readEditionTier = vi.fn(async () => 'pro' as const);
  const root = document.createElement('div');
  document.body.append(root);
  const page = mountWorld(root, { ...SHELL, readEditionTier });
  try {
    expect(shown(root).busy).toBe('true');
    expect(readEditionTier).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1_000);
    expect(shown(root).busy).toBe('true');
    expect(readEditionTier).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(COLD_OFFICE_READ_MS);
    expect(shown(root).busy).toBe('false');
    expect(readEditionTier).toHaveBeenCalledTimes(1);
  } finally { page.dispose(); }
});
