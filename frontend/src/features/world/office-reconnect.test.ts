// @vitest-environment jsdom
/** Synthetic fault journey through the actual studio, journal, endpoint facade and transport.
 * Only the scene and fetch are substituted; no browser profile or external network is used. */
import { afterEach, expect, it, vi } from 'vitest';
import { mountWorld } from './app';
import { t } from '../../i18n';
import type { PushPort } from './live';
import type { OpenTarget } from './scene';

const scene: { open?: (target: OpenTarget) => void } = {};
vi.mock('./office', () => ({ createOffice: (ports: { open(target: OpenTarget): void }) => {
  scene.open = ports.open;
  return { element: document.createElement('div'), update() {}, walk() {}, select() {}, restoreFocus() {},
    resize() {}, setInsets() {}, destroy() {}, documentCounts: () => ({ reports: 0, deliverables: 0 }) };
} }));

const PROJECT = '/synthetic-a';
const LEAD = 'synthetic-lead-a';
const response = (data: unknown, status = 200) => new Response(JSON.stringify(status === 200 ? { meta: {}, data } : {}),
  { status, headers: { 'content-type': 'application/json' } });
const frames: FrameRequestCallback[] = [];
const drain = async () => {
  for (let i = 0; i < 80; i++) { await Promise.resolve(); for (const frame of frames.splice(0)) frame(0); }
};

afterEach(() => { vi.unstubAllGlobals(); document.body.replaceChildren(); scene.open = undefined; });

it.each(['reconnect', 'cancel'] as const)('%s replaces a stranded deliverables read and the real person panel settles', async action => {
  frames.length = 0;
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { frames.push(callback); return frames.length; });
  vi.stubGlobal('cancelAnimationFrame', () => {});
  let reconnect: (() => void) | undefined;
  const push: PushPort = { subscribe: () => () => {}, connected: () => true,
    onReconnect: fn => { reconnect = fn; return () => { reconnect = undefined; }; } };
  let deliverableRequests = 0;
  let firstSignal: AbortSignal | undefined;
  vi.stubGlobal('fetch', vi.fn((input: string, init?: RequestInit) => {
    const path = new URL(input, 'http://synthetic.invalid').pathname;
    if (path === '/api/v4/folders') return Promise.resolve(response({ items: [{ id: 'a', name: 'Synthetic', projectPath: PROJECT, projectPaths: [PROJECT] }] }));
    if (path === '/api/v4/project/coordination') return Promise.resolve(response({ projectPath: PROJECT, availability: 'available', conversationId: LEAD, revision: 1 }));
    if (path === '/api/v4/project/coordination/conversations') return Promise.resolve(response({ conversations: [], nextCursor: null, coverage: 'complete' }));
    if (path === '/api/v4/project/coordination/assignments') return Promise.resolve(response({ assignments: [], olderCursor: null, newerCursor: null }));
    if (path === '/api/v4/project/coordination/progress') return Promise.resolve(response({ projectPath: PROJECT, conversationId: LEAD, bindingRevision: 1,
      board: { revision: 1, updatedAt: 1, summary: 'Synthetic board', tasks: [] } }));
    if (path === '/api/v4/project/coordination/reports') return Promise.resolve(response({ projectPath: PROJECT, conversationId: LEAD, bindingRevision: 1, unread: false, latest: null }));
    if (path === '/api/v4/project/coordination/deliverables') {
      deliverableRequests++;
      if (deliverableRequests === 1) {
        firstSignal = init?.signal || undefined;
        return new Promise<Response>((_resolve, reject) => firstSignal?.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')), { once: true }));
      }
      return Promise.resolve(response({ conversationId: LEAD, tasks: [], otherCount: 0, nextCursor: null, items: [] }));
    }
    return Promise.resolve(response(null, 404));
  }));
  const root = document.createElement('div'); document.body.append(root);
  const world = mountWorld(root, { openConversation() {}, openQuestion() {}, answerPorts: () => undefined,
    downloadUrl: () => '', confirmDefault: async () => {}, dock() {}, classic() {}, push });
  try {
    await drain();
    expect(world.office()?.people.has(LEAD)).toBe(true);
    scene.open!({ kind: 'person', id: LEAD });
    await vi.dynamicImportSettled();
    await vi.waitFor(() => {
      expect(root.querySelector('[data-section="progress"]')).not.toBeNull();
    });
    await drain();
    expect(root.querySelector('[data-section="progress"]')?.getAttribute('aria-busy')).toBe('true');
    expect(deliverableRequests).toBe(1);
    if (action === 'reconnect') reconnect!();
    else {
      const cancel = root.querySelector<HTMLButtonElement>('[data-section="progress"] button')!;
      expect(cancel.textContent).toBe(t('common.cancel'));
      expect(cancel.tabIndex).toBe(0);
      cancel.focus(); cancel.click(); await drain();
      const retry = root.querySelector<HTMLButtonElement>('[data-section="progress"] button')!;
      expect(retry.textContent).toBe(t('world.brief.retry'));
      expect(document.activeElement).toBe(retry);
      expect(root.querySelector('[data-section="progress"]')?.textContent).toContain(t('err.k.aborted.chip'));
      retry.click();
    }
    await drain();
    const progress = root.querySelector('[data-section="progress"]');
    console.info('synthetic-recovery', JSON.stringify({ action, requests: deliverableRequests, firstAborted: firstSignal?.aborted,
      busy: progress?.getAttribute('aria-busy'), retry: !!progress?.querySelector('button') }));
    expect(deliverableRequests).toBe(2);
    expect(firstSignal?.aborted).toBe(true);
    expect(progress?.getAttribute('aria-busy')).toBe('false');
  } finally { world.dispose(); }
});
