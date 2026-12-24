// @vitest-environment jsdom
/** A report denial through the real studio projection: old report evidence must
 * disappear at once, while a retryable failure keeps the last authorized data. */
import { afterEach, expect, it, vi } from 'vitest';
import { mountWorld } from './app';
import { createWorldLive, type WorldLive } from './live';
import type { OpenTarget } from './scene';
import { LEAD, PROJECT, memberRunning, reportProgress, teamPage } from './testing/recorded';

const scene: { open?: (target: OpenTarget) => void } = {};
vi.mock('./office', () => ({ createOffice: (ports: { open(target: OpenTarget): void }) => {
  scene.open = ports.open;
  return { element: document.createElement('div'), update() {}, walk() {}, select() {}, restoreFocus() {},
    resize() {}, setInsets() {}, destroy() {}, documentCounts: () => ({ reports: 0, deliverables: 0 }) };
} }));

const answer = (data: unknown, status = 200) => new Response(JSON.stringify(status === 200 ? { meta: {}, data } : {}),
  { status, headers: { 'content-type': 'application/json' } });
const frames: FrameRequestCallback[] = [];
let reportStatus = 200;
const report = { ...reportProgress, unread: true, latest: { ...reportProgress.latest!, title: 'Old synthetic report',
  content: 'Old synthetic report\n\nThis body belonged to the prior report.' } };
afterEach(() => { vi.unstubAllGlobals(); document.body.replaceChildren(); scene.open = undefined; reportStatus = 200; });

it('removes a prior report at once on 401 and keeps it on a retryable 500 until a later denial', async () => {
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { frames.push(callback); return frames.length; });
  vi.stubGlobal('cancelAnimationFrame', () => {});
  vi.stubGlobal('fetch', vi.fn((url: string) => {
    const path = new URL(url, 'http://synthetic.invalid').pathname;
    if (path === '/api/v4/folders') return Promise.resolve(answer({ items: [{ id: 'f', name: 'Synthetic', projectPath: PROJECT, projectPaths: [PROJECT] }] }));
    if (path === '/api/v4/router' || path === '/api/v4/router/watchdog' || path === '/api/v4/router/office') return Promise.resolve(answer(null, 404));
    if (path === '/api/v4/project/coordination') return Promise.resolve(answer({ projectPath: PROJECT, conversationId: LEAD, revision: 1, availability: 'available' }));
    if (path === '/api/v4/project/coordination/conversations') return Promise.resolve(answer(teamPage(memberRunning)));
    if (path === '/api/v4/project/coordination/assignments') return Promise.resolve(answer({ assignments: [], olderCursor: null, newerCursor: null }));
    if (path === '/api/v4/project/coordination/progress') return Promise.resolve(answer({ ...reportProgress, board: { revision: 1, updatedAt: 1, summary: 'Synthetic board', tasks: [] } }));
    if (path === '/api/v4/project/coordination/reports') return Promise.resolve(reportStatus === 200 ? answer(report) : answer(null, reportStatus));
    if (path === '/api/v4/project/coordination/deliverables') return new Promise(() => {}); // a cold journal keeps the report provisional
    if (path.startsWith('/api/v4/conversations/')) return Promise.resolve(answer({ turns: [] }));
    return Promise.resolve(answer(null, 404));
  }));
  const root = document.createElement('div'); document.body.append(root);
  let live!: WorldLive;
  const page = mountWorld(root, { openConversation() {}, openQuestion() {}, answerPorts: () => undefined,
    downloadUrl: () => '', confirmDefault: async () => {}, dock() {}, classic() {}, push: null },
  { live: onChange => (live = createWorldLive(onChange, null)) });
  const settle = async () => { for (let i = 0; i < 40; i++) { await new Promise(resolve => setTimeout(resolve, 0)); for (const frame of frames.splice(0)) frame(0); } };
  try {
    await settle();
    console.info('synthetic-report-initial', JSON.stringify({ teams: live.state.teams.map(team => [team.key, team.reports.status,
      team.reports.value?.latest?.title, team.reports.denied]) }));
    expect(page.office()?.people.has(LEAD)).toBe(true);
    console.info('synthetic-report-person', JSON.stringify({ person: page.office()?.people.get(LEAD)?.role,
      report: live.state.teams[0].reports.value?.latest?.title }));
    scene.open!({ kind: 'person', id: LEAD });
    await vi.dynamicImportSettled();
    await vi.waitFor(() => {
      for (const frame of frames.splice(0)) frame(0);
      expect(root.querySelector('.w-panel-head')?.getAttribute('data-person')).toBe(LEAD);
    });
    await settle();
    expect(root.querySelector('.w-brief')?.textContent).toContain('Old synthetic report');
    expect(page.office()?.documents.some(document => document.title.includes('Old synthetic report'))).toBe(true);

    reportStatus = 500;
    live.refreshAll();
    await settle();
    expect(live.state.teams[0].reports.denied).toBe(false);
    expect(page.office()?.documents.some(document => document.title.includes('Old synthetic report'))).toBe(true);
    expect(root.querySelector('.w-brief')?.textContent).toContain('Old synthetic report');

    reportStatus = 401;
    live.refreshAll();
    await settle();
    expect(live.state.teams[0].reports.denied).toBe(true);
    expect(page.office()?.documents.some(document => document.title.includes('Old synthetic report'))).toBe(false);
    expect(root.querySelector('.w-brief')?.textContent).not.toContain('Old synthetic report');
    console.info('synthetic-report-denial', JSON.stringify({ denied: live.state.teams[0].reports.denied,
      documents: page.office()?.documents.length }));
  } finally { page.dispose(); }
});
