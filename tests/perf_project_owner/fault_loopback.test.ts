// Real Node fetch + real loopback HTTP against the shipped surface/transport in
// jsdom. The server is synthetic; there is no real browser, app server, auth,
// storage or SSE. The fetch guard refuses other origins, but is not an OS firewall.
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createProjectCoordinationSurface } from '../../frontend/src/features/project-coordination-surface';
import { createProjectEndpoints } from '../../frontend/src/api/endpoint-registry/project';
import { createEndpointPorts } from '../../frontend/src/api/endpoint-registry/ports';
import { apiTransport } from '../../frontend/src/api/transport';

vi.mock('../../frontend/src/i18n', () => ({ t: (key: string) => key }));

type Action = 'hold' | '500' | 'drop' | 'ok';
type ServerCall = { project: string; endpoint: string; action: Action; response: http.ServerResponse; closed: boolean };
type FetchCall = { project: string; endpoint: string; active: boolean; outcome?: string };
let server: http.Server, origin: string, path: string;
let serverCalls: ServerCall[], fetchCalls: FetchCall[], forbidden: string[];
let plans: Map<string, Action>;
let surface: ReturnType<typeof createProjectCoordinationSurface> | undefined;
const nativeFetch = globalThis.fetch;
// Use the repository's test hang guard, not a host-speed performance limit.
const eventually = <T>(check: () => T) => vi.waitFor(check, { timeout: 300_000 });

const key = (project: string, endpoint: string) => `${project}:${endpoint}`;
const endpoints = ['coordination', 'coordination/progress', 'coordination/reports'];
function send(call: ServerCall) {
  const leader = `leader-${call.project.slice(1)}`;
  const base = { projectPath: call.project, conversationId: leader };
  const data = call.endpoint === 'coordination'
    ? { ...base, revision: 1, availability: 'available', capabilities: { assign: false, sendMessage: false, steerSubagent: false } }
    : call.endpoint === 'coordination/progress' ? { ...base, bindingRevision: 1, board: null }
      : { ...base, bindingRevision: 1, unread: false, latest: null };
  call.response.writeHead(200, { 'Content-Type': 'application/json' });
  call.response.end(JSON.stringify({ meta: {}, data }));
}
function release(project: string, endpoint: string) {
  const matches = serverCalls.filter(c => c.project === project && c.endpoint === endpoint && c.action === 'hold');
  expect(matches).toHaveLength(1);
  send(matches[0]);
}
// fetch resolves at response headers: this counts requests awaiting headers,
// not necessarily completion of response body consumption or all transport work.
function pending(project: string) {
  return fetchCalls.filter(c => c.project === project && c.active).map(c => c.endpoint).sort();
}
function row() { return document.querySelector<HTMLElement>('#sidebar .coordination-leader')!; }
async function waitForPending(project: string, expected: string[]) {
  await eventually(() => expect(pending(project)).toEqual(expected));
}
function mount() {
  const api = createProjectEndpoints(createEndpointPorts(apiTransport, () => 'en'));
  surface = createProjectCoordinationSurface({
    sidebar: document.querySelector('#sidebar')!, canvas: document.querySelector('#canvas')!, mode: 'sidebar',
    sidebarPath: () => path,
    scope: () => ({ path, currentPath: () => path, currentConversationId: '', binding: api.coordination,
      progress: { read: api.coordinatorProgress }, reports: { read: api.coordinatorReports, markRead: api.markCoordinatorReportRead },
      board: api.board, bind: api.bindCoordinator, navigate: () => {}, openEvidence: () => {} }),
    details: () => {}, history: () => {}, create: () => {},
  });
  void surface.refresh();
  return surface;
}

beforeEach(async () => {
  path = '/synthetic'; serverCalls = []; fetchCalls = []; forbidden = []; plans = new Map(); surface = undefined;
  document.body.innerHTML = '<aside id="sidebar"></aside><main id="canvas"></main>';
  server = http.createServer((request, response) => {
    const url = new URL(request.url || '/', 'http://localhost');
    const project = url.searchParams.get('path') || '';
    const endpoint = url.pathname.replace('/api/v4/project/', '');
    if (request.method !== 'GET' || !endpoints.includes(endpoint)) { response.writeHead(404).end(); return; }
    const action = plans.get(key(project, endpoint)) || 'ok';
    plans.delete(key(project, endpoint));
    const call: ServerCall = { project, endpoint, action, response, closed: false };
    serverCalls.push(call);
    response.on('close', () => { call.closed = true; });
    if (action === 'drop') request.socket.destroy();
    else if (action === '500') response.writeHead(500, { 'Content-Type': 'application/json' }).end('{"error":"synthetic failure"}');
    else if (action === 'ok') send(call);
  });
  await new Promise<void>(resolve => server.listen(0, '127.0.0.1', resolve));
  origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  (window as Window & { apiUrl?: (path: string) => string }).apiUrl = value => origin + value;
  vi.stubGlobal('fetch', (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input), origin);
    if (url.origin !== origin) { forbidden.push(url.href); throw new Error('non-fixture network refused'); }
    const call: FetchCall = { project: url.searchParams.get('path') || '',
      endpoint: url.pathname.replace('/api/v4/project/', ''), active: true };
    fetchCalls.push(call);
    return nativeFetch(url, init).then(response => { call.outcome = `http-${response.status}`; return response; },
      error => { call.outcome = 'failed'; throw error; }).finally(() => { call.active = false; });
  });
});

afterEach(async () => {
  surface?.destroy();
  server.closeAllConnections();
  await new Promise<void>(resolve => server.close(() => resolve()));
  vi.unstubAllGlobals();
  delete (window as Window & { apiUrl?: (path: string) => string }).apiUrl;
  document.body.replaceChildren();
  expect(forbidden).toEqual([]);
});

it('measures loading against real held localhost HTTP requests', async () => {
  for (const endpoint of endpoints) plans.set(key(path, endpoint), 'hold');
  mount();
  await eventually(() => expect(serverCalls).toHaveLength(3));
  expect(pending(path)).toEqual(endpoints);
  expect(row().getAttribute('aria-busy')).toBe('true');
  release(path, 'coordination');
  await eventually(() => expect(row().dataset.coordinatorId).toBe('leader-synthetic'));
  await waitForPending(path, ['coordination/progress', 'coordination/reports']);
  expect(row().getAttribute('role')).toBe('button');
  expect(row().querySelector('.coordination-leader-meta')?.textContent).toBe('common.loading');
  release(path, 'coordination/progress');
  await waitForPending(path, ['coordination/reports']);
  expect(row().querySelector('.coordination-leader-meta')?.textContent).toBe('common.loading');
  release(path, 'coordination/reports');
  await waitForPending(path, []);
  await eventually(() => expect(row().querySelector('.coordination-leader-meta')?.textContent).not.toBe('common.loading'));
  console.log('loopback HTTP: requests awaiting headers 3 -> 2 -> 1 -> 0; loading while optional reads remained');
});

it.each(['500', 'drop'] as const)('recovers a real loopback %s binding failure on an online signal', async fault => {
  plans.set(key(path, 'coordination'), fault); mount();
  await eventually(() => expect(document.querySelector('.coordination-read-error')).not.toBeNull());
  await waitForPending(path, []);
  const firstBinding = fetchCalls.filter(c => c.endpoint === 'coordination');
  expect(firstBinding).toHaveLength(1);
  expect(firstBinding[0].outcome).toBe(fault === '500' ? 'http-500' : 'failed');
  window.dispatchEvent(new Event('online'));
  await eventually(() => expect(row().dataset.coordinatorId).toBe('leader-synthetic'));
  await waitForPending(path, []);
  expect(fetchCalls.filter(c => c.endpoint === 'coordination')).toHaveLength(2);
  expect(document.querySelector('.coordination-read-error')).toBeNull();
  console.log(`loopback HTTP: ${fault} -> no client requests pending -> one online-triggered successful binding retry`);
});

it('lets the actual 12-second timer abort a real held HTTP request', async () => {
  plans.set(key(path, 'coordination'), 'hold'); mount();
  await eventually(() => expect(serverCalls).toHaveLength(3));
  await waitForPending(path, ['coordination']);
  const started = performance.now();
  await eventually(() => expect(document.querySelector('.coordination-read-error')?.textContent).toContain('err.k.timeout.chip'));
  await waitForPending(path, []);
  expect(fetchCalls.find(c => c.endpoint === 'coordination')?.outcome).toBe('failed');
  await eventually(() => expect(serverCalls.find(c => c.endpoint === 'coordination')?.closed).toBe(true));
  console.log(`loopback HTTP: timeout observed after ${(performance.now() - started).toFixed(0)} ms; client failed, server socket closed`);
});

it('cancels old loopback requests on project switch despite duplicate refreshes', async () => {
  for (const endpoint of endpoints) plans.set(key(path, endpoint), 'hold');
  const view = mount();
  await eventually(() => expect(serverCalls).toHaveLength(3));
  void view.refresh(true); void view.refresh(true); void view.refresh(true);
  expect(fetchCalls.filter(c => c.project === '/synthetic')).toHaveLength(3);
  path = '/replacement'; void view.refresh();
  await eventually(() => expect(row().dataset.coordinatorId).toBe('leader-replacement'));
  await waitForPending('/synthetic', []); await waitForPending('/replacement', []);
  expect(fetchCalls.filter(c => c.project === '/synthetic').every(c => c.outcome === 'failed')).toBe(true);
  await eventually(() => expect(serverCalls.filter(c => c.project === '/synthetic').every(c => c.closed)).toBe(true));
  expect(row().dataset.coordinatorId).toBe('leader-replacement');
  console.log('loopback HTTP: duplicate refreshes did not multiply old requests; switch closed all 3 old sockets');
});
