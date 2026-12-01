// @vitest-environment jsdom
/** Classic coordinator sidebar through the real endpoint facade and transport, with synthetic fetch only. */
import { afterEach, expect, it, vi } from 'vitest';
import { createProjectCoordinationSurface } from './project-coordination-surface';
import { createProjectEndpoints } from '../api/endpoint-registry/project';
import { createEndpointPorts } from '../api/endpoint-registry/ports';
import { apiTransport } from '../api/transport';
import { t } from '../i18n';

const path = '/synthetic-project';
const leader = 'synthetic-leader';
const answer = (data: unknown) => new Response(JSON.stringify({ meta: {}, data }), { headers: { 'content-type': 'application/json' } });
afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); document.body.replaceChildren(); });

it('shows completed board data without waiting for a stalled unrelated report', async () => {
  vi.useFakeTimers();
  let reportSignal: AbortSignal | undefined;
  const requests: string[] = [];
  vi.stubGlobal('fetch', vi.fn((input: string, init: RequestInit) => {
    const endpoint = new URL(input, 'http://synthetic.invalid').pathname;
    requests.push(endpoint);
    if (endpoint.endsWith('/reports')) {
      reportSignal = init.signal!;
      return new Promise<Response>((_resolve, reject) => reportSignal!.addEventListener('abort', () => reject(reportSignal!.reason), { once: true }));
    }
    if (endpoint.endsWith('/progress')) return Promise.resolve(answer({ projectPath: path, conversationId: leader, bindingRevision: 1,
      board: { revision: 1, updatedAt: 1, summary: 'Synthetic work', tasks: [{ title: 'Synthetic task', status: 'in_progress' }] } }));
    return Promise.resolve(answer({ projectPath: path, conversationId: leader, revision: 1, availability: 'available',
      capabilities: { assign: false, sendMessage: false, steerSubagent: false } }));
  }));
  const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'zh'));
  const sidebar = document.createElement('div'); const canvas = document.createElement('div');
  document.body.append(sidebar, canvas);
  const navigate = vi.fn();
  const surface = createProjectCoordinationSurface({ sidebar, canvas, mode: 'sidebar', sidebarPath: () => path,
    scope: () => ({ path, currentConversationId: '', currentPath: () => path, binding: api.coordination,
      progress: { read: api.coordinatorProgress }, reports: { read: api.coordinatorReports, markRead: api.markCoordinatorReportRead },
      board: async () => null, bind: vi.fn(), navigate, openEvidence() {} }), details() {}, history() {}, create() {} });
  const flight = surface.refresh();
  try {
    await vi.advanceTimersByTimeAsync(0);
    const row = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    const before = { requests: requests.length, busy: row.getAttribute('aria-busy'), text: row.querySelector('.coordination-leader-meta')?.textContent };
    row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(navigate).toHaveBeenCalledWith(leader);
    await vi.advanceTimersByTimeAsync(11_999);
    console.info('synthetic-classic-partial', JSON.stringify({ ...before, after: row.querySelector('.coordination-leader-meta')?.textContent,
      reportAborted: reportSignal?.aborted }));
    expect(sidebar.querySelector('.coordination-leader-meta')?.textContent).toBe(t('coordinatorProgress.sidebar.active', { count: 1 }));
  } finally { surface.destroy(); await vi.advanceTimersByTimeAsync(0); await flight; }
});

it('ends the sidebar loading row at the coordination read deadline when the binding never answers', async () => {
  vi.useFakeTimers();
  let bindingSignal: AbortSignal | undefined;
  vi.stubGlobal('fetch', vi.fn((input: string, init: RequestInit) => {
    const endpoint = new URL(input, 'http://synthetic.invalid').pathname;
    if (endpoint.endsWith('/coordination')) {
      bindingSignal = init.signal!;
      return new Promise<Response>((_resolve, reject) => bindingSignal!.addEventListener('abort', () => reject(bindingSignal!.reason), { once: true }));
    }
    if (endpoint.endsWith('/progress')) return Promise.resolve(answer({ projectPath: path, conversationId: leader, bindingRevision: 1, board: null }));
    return Promise.resolve(answer(undefined));
  }));
  const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'zh'));
  const sidebar = document.createElement('div'); const canvas = document.createElement('div');
  document.body.append(sidebar, canvas);
  const surface = createProjectCoordinationSurface({ sidebar, canvas, mode: 'sidebar', sidebarPath: () => path,
    scope: () => ({ path, currentConversationId: '', currentPath: () => path, binding: api.coordination,
      progress: { read: api.coordinatorProgress }, reports: { read: api.coordinatorReports, markRead: api.markCoordinatorReportRead },
      board: async () => null, bind: vi.fn(), navigate: vi.fn(), openEvidence() {} }), details() {}, history() {}, create() {} });
  const flight = surface.refresh();
  try {
    await vi.advanceTimersByTimeAsync(0);
    const pending = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    expect(pending.getAttribute('aria-busy')).toBe('true');
    expect(pending.querySelector('.coordination-leader-meta')?.textContent).toBe(t('common.loading'));
    await vi.advanceTimersByTimeAsync(11_999);
    expect(bindingSignal?.aborted).toBe(false);
    expect(sidebar.querySelector<HTMLElement>('.coordination-leader')?.getAttribute('aria-busy')).toBe('true');
    await vi.advanceTimersByTimeAsync(1);
    expect(bindingSignal?.aborted).toBe(true);
    await vi.advanceTimersByTimeAsync(0);
    const settled = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    expect(settled.getAttribute('aria-busy')).toBeNull();
    expect(settled.querySelector('.coordination-leader-meta')?.textContent).toBe(t('projectCoordination.error'));
    expect(sidebar.textContent).toContain(t('err.k.timeout.chip'));
  } finally { surface.destroy(); await vi.advanceTimersByTimeAsync(0); await flight; }
});
