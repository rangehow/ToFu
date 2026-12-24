// @vitest-environment jsdom
/** Verifies that mountWorld lazily loads ./panel and ./brief on first open via minimal hidden
 * placeholders: cold mount stays unloaded with closed state, concurrent/repeated opens coalesce onto
 * one in-flight import (rendering only the latest target), close/dispose while loading cancels
 * instantiation cleanly, and failed imports reset the cached promise and recover on retry. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Brief } from './brief';
import type { CustomHeaderSpec, PanelIdentity, PanelPorts } from './panel';
import type { OpenTarget } from './scene';
import { fixtureLive, type FixtureSnapshot } from './preview/fixture';
import {
  LEAD, PROJECT, REPORTER, assignmentReported, memberRunning, progressOverdue, reportProgress, reporterBusy, teamPage,
} from './testing/recorded';

const NOW = 1794533400000;

const sceneState = vi.hoisted(() => ({
  openTarget: null as ((target: OpenTarget) => void) | null,
  restoreFocus: vi.fn(),
  select: vi.fn(),
  setInsets: vi.fn(),
}));

vi.mock('./office', () => ({
  createOffice: (ports: { open(target: OpenTarget): void }) => {
    sceneState.openTarget = ports.open;
    return {
      element: document.createElement('div'),
      update: () => {},
      walk: () => {},
      select: sceneState.select,
      restoreFocus: sceneState.restoreFocus,
      resize: () => {},
      setInsets: sceneState.setInsets,
      destroy: () => {},
      documentCounts: () => ({ reports: 0, deliverables: 0 }),
    };
  },
}));

vi.mock('./drawers', () => ({
  createOfficeDrawer: () => {
    const el = document.createElement('section');
    el.className = 'w-drawer';
    el.hidden = true;
    return {
      element: el,
      renderPayroll() { el.hidden = false; },
      renderDesk() { el.hidden = false; },
      mode: () => 'payroll' as const,
      isOpen: () => !el.hidden,
      hide() { el.hidden = true; },
      focus() {},
    };
  },
}));

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeSnapshot(reportKind: 'progress' | 'delivery' = 'progress'): FixtureSnapshot {
  return {
    capturedAt: NOW,
    teams: [{
      kind: 'project',
      key: PROJECT,
      name: 'tofu',
      color: '#58b7a8',
      leadId: LEAD,
      order: 0,
      team: teamPage(memberRunning, reporterBusy),
      assignments: [assignmentReported],
      progress: progressOverdue,
      reports: reportProgress.latest
        ? { ...reportProgress, unread: true, latest: { ...reportProgress.latest, kind: reportKind } }
        : reportProgress,
      questionTurns: [],
    }],
  };
}

interface FakePanelRecord {
  ports: PanelPorts;
  head: HTMLElement;
  body: HTMLElement;
  renders: Array<{ personId: string; viewMode: 'brief' | 'chat'; expanded: boolean }>;
  customHeaders: CustomHeaderSpec[];
  wideValues: boolean[];
  expandTasksCalls: number;
  hideCalls: number;
  focusCalls: number;
  isOpen: () => boolean;
  person: () => string;
}

function createFakePanel(ports: PanelPorts): { instance: ReturnType<typeof import('./panel').createPanel>; record: FakePanelRecord } {
  const head = document.createElement('header');
  head.className = 'w-panel-head';
  head.dataset.mounted = 'true';
  head.hidden = true;
  const body = document.createElement('section');
  body.className = 'w-brief';
  body.dataset.mounted = 'true';
  body.hidden = true;
  let personId = '';
  let tasksExpanded = false;
  const record: FakePanelRecord = {
    ports,
    head,
    body,
    renders: [],
    customHeaders: [],
    wideValues: [],
    expandTasksCalls: 0,
    hideCalls: 0,
    focusCalls: 0,
    isOpen: () => !head.hidden,
    person: () => personId,
  };
  const instance = {
    head,
    body,
    render(brief: Brief, _identity: PanelIdentity, _now: number, viewMode: 'brief' | 'chat' = 'brief') {
      personId = brief.person.id;
      head.dataset.person = personId;
      head.hidden = false;
      body.hidden = viewMode === 'chat';
      record.renders.push({ personId, viewMode, expanded: tasksExpanded });
      tasksExpanded = false;
    },
    renderCustomHeader(spec: CustomHeaderSpec) {
      personId = '';
      head.dataset.person = spec.id;
      head.hidden = false;
      body.hidden = true;
      record.customHeaders.push(spec);
      tasksExpanded = false;
    },
    setWide(wide: boolean) { record.wideValues.push(wide); },
    expandTasks() {
      record.expandTasksCalls += 1;
      tasksExpanded = true;
    },
    person: () => personId,
    isOpen: () => !head.hidden,
    hide() {
      record.hideCalls += 1;
      head.hidden = true;
      body.hidden = true;
      personId = '';
      tasksExpanded = false;
    },
    focus() { record.focusCalls += 1; },
  };
  return { instance, record };
}

describe('mountWorld lazy panel and brief loading', () => {
  const frames: FrameRequestCallback[] = [];
  const paint = () => { for (const frame of frames.splice(0)) frame(0); };

  beforeEach(() => {
    vi.resetModules();
    frames.length = 0;
    sceneState.openTarget = null;
    sceneState.restoreFocus.mockReset();
    sceneState.select.mockReset();
    sceneState.setInsets.mockReset();
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => frames.push(cb));
    vi.stubGlobal('cancelAnimationFrame', () => {});
  });

  afterEach(() => {
    vi.doUnmock('./panel');
    vi.doUnmock('./brief');
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.replaceChildren();
  });

  function mockPanelBundle(opts: { gate?: Promise<void>; onPanelLoad?: () => void; shouldFail?: () => boolean } = {}) {
    const state = { panelLoads: 0, briefLoads: 0, briefCalls: 0, panels: [] as FakePanelRecord[] };
    vi.doMock('./panel', async () => {
      state.panelLoads += 1;
      opts.onPanelLoad?.();
      if (opts.gate) await opts.gate;
      if (opts.shouldFail?.()) throw new Error('panel chunk offline');
      return {
        createPanel: (ports: PanelPorts) => {
          const { instance, record } = createFakePanel(ports);
          state.panels.push(record);
          return instance;
        },
      };
    });
    vi.doMock('./brief', async () => {
      state.briefLoads += 1;
      return {
        projectBrief: (person: Brief['person']): Brief => {
          state.briefCalls += 1;
          return {
            person,
            lead: { kind: 'none' },
            decisions: [],
            overdue: [],
            task: '',
            steps: [],
            checks: [],
            review: null,
            delivery: null,
            board: null,
            journal: { status: 'ok', days: [], files: [], more: false, loadingMore: false, error: '' },
          };
        },
      };
    });
    return state;
  }

  async function mountTestWorld(reportKind: 'progress' | 'delivery' = 'progress', handleDeliverables = false) {
    const { mountWorld } = await import('./app');
    const root = document.createElement('div');
    document.body.append(root);
    const dock = vi.fn();
    const openedDeliverables: unknown[] = [];
    const world = mountWorld(
      root,
      {
        openConversation() {},
        openQuestion() {},
        answerPorts: () => undefined,
        downloadUrl: id => id,
        confirmDefault: async () => {},
        dock,
        classic() {},
        push: null,
      },
      {
        now: () => NOW,
        live: onChange => fixtureLive(makeSnapshot(reportKind), onChange),
        ...(handleDeliverables
          ? { deliverables: () => ({ open: item => { openedDeliverables.push(item); return true; }, openSource: () => true }) }
          : {}),
      },
    );
    paint();
    return { root, world, dock, openedDeliverables };
  }

  it('keeps ./panel and ./brief unloaded on cold mount with hidden empty placeholders and ignores closed reads/Escape/deliverables', async () => {
    const state = mockPanelBundle();
    const { root, world, dock, openedDeliverables } = await mountTestWorld('delivery', true);
    try {
      expect(state.panelLoads).toBe(0);
      expect(state.briefLoads).toBe(0);
      expect(state.panels).toHaveLength(0);

      const head = root.querySelector<HTMLElement>('.w-panel-head')!;
      const body = root.querySelector<HTMLElement>('.w-brief')!;
      expect(head.tagName).toBe('HEADER');
      expect(body.tagName).toBe('SECTION');
      expect(head.hidden).toBe(true);
      expect(body.hidden).toBe(true);
      expect(head.childElementCount).toBe(0);
      expect(body.childElementCount).toBe(0);
      expect(head.getAttribute('aria-labelledby')).toBe('w-panel-name');
      expect(body.getAttribute('aria-labelledby')).toBe('w-panel-name');

      // While unloaded and closed, Escape does not treat the panel as open or trigger loading.
      const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      document.body.dispatchEvent(esc);
      expect(esc.defaultPrevented).toBe(false);
      expect(dock).not.toHaveBeenCalled();
      expect(sceneState.restoreFocus).not.toHaveBeenCalled();

      // Route/repaint/resize and unknown-person opens stay unloaded.
      world.route('/world');
      paint();
      window.dispatchEvent(new Event('resize'));
      paint();
      sceneState.openTarget!({ kind: 'person', id: 'nonexistent-person' });
      paint();
      expect(dock).not.toHaveBeenCalled();

      // A deliverable handled directly by deliverables.open does not load the panel.
      const delivery = world.office()!.documents.find(doc => doc.kind === 'deliverable');
      expect(delivery).toBeTruthy();
      sceneState.openTarget!({ kind: 'document', id: delivery!.id });
      expect(openedDeliverables).toHaveLength(1);
      expect(dock).not.toHaveBeenCalled();

      expect(state.panelLoads).toBe(0);
      expect(state.briefLoads).toBe(0);
      expect(state.panels).toHaveLength(0);
    } finally {
      world.dispose();
    }
  });

  it('loads ./panel and ./brief once, coalescing concurrent opens onto the latest target', async () => {
    const gate = deferred<void>();
    const requested = deferred<void>();
    const state = mockPanelBundle({ gate: gate.promise, onPanelLoad: () => requested.resolve() });
    const { root, world, dock } = await mountTestWorld();
    try {
      const headPlaceholder = root.querySelector<HTMLElement>('.w-panel-head')!;
      const bodyPlaceholder = root.querySelector<HTMLElement>('.w-brief')!;

      sceneState.openTarget!({ kind: 'person', id: LEAD, mode: 'board' });
      await requested.promise;
      expect(state.panelLoads).toBe(1);
      expect(state.briefLoads).toBe(1);
      expect(state.panels).toHaveLength(0);
      expect(headPlaceholder.hidden).toBe(false);
      expect(headPlaceholder.getAttribute('aria-busy')).toBe('true');
      expect(bodyPlaceholder.hidden).toBe(false);
      expect(bodyPlaceholder.getAttribute('aria-busy')).toBe('true');
      expect(dock).toHaveBeenLastCalledWith('brief');

      // Switch target while still loading: reuses the single in-flight import and drops stale board flag.
      sceneState.openTarget!({ kind: 'person', id: REPORTER });
      expect(state.panelLoads).toBe(1);
      expect(state.briefLoads).toBe(1);
      expect(state.panels).toHaveLength(0);
      expect(root.querySelector('#w-panel-name')?.textContent).toBe(world.office()!.people.get(REPORTER)!.name);

      gate.resolve();
      await vi.dynamicImportSettled();

      expect(state.panelLoads).toBe(1);
      expect(state.briefLoads).toBe(1);
      expect(state.panels).toHaveLength(1);
      const panel = state.panels[0];
      expect(panel.renders).toEqual([{ personId: REPORTER, viewMode: 'brief', expanded: false }]);
      expect(panel.expandTasksCalls).toBe(0);
      expect(panel.focusCalls).toBe(1);
      expect(panel.isOpen()).toBe(true);
      expect(panel.person()).toBe(REPORTER);
      expect(headPlaceholder.isConnected).toBe(false);
      expect(bodyPlaceholder.isConnected).toBe(false);
      expect(root.querySelector('.w-panel-head[data-mounted="true"]')).toBe(panel.head);
      expect(root.querySelector('.w-brief[data-mounted="true"]')).toBe(panel.body);

      // Subsequent open uses the mounted panel synchronously with expandTasks preserved.
      sceneState.openTarget!({ kind: 'person', id: LEAD, mode: 'board' });
      expect(state.panelLoads).toBe(1);
      expect(state.panels).toHaveLength(1);
      expect(panel.expandTasksCalls).toBe(1);
      expect(panel.renders[1]).toEqual({ personId: LEAD, viewMode: 'brief', expanded: true });

      // Escape closes the open panel.
      const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      document.body.dispatchEvent(esc);
      expect(esc.defaultPrevented).toBe(true);
      expect(panel.hideCalls).toBe(1);
      expect(panel.isOpen()).toBe(false);
      expect(dock).toHaveBeenLastCalledWith('closed');
    } finally {
      gate.resolve();
      world.dispose();
    }
  });

  it('coalesces close-and-reopen while loading and hides body placeholder for custom headers', async () => {
    const gate = deferred<void>();
    const requested = deferred<void>();
    const state = mockPanelBundle({ gate: gate.promise, onPanelLoad: () => requested.resolve() });
    const { root, world, dock } = await mountTestWorld();
    try {
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      await requested.promise;
      expect(root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(false);

      // Close via placeholder close button while loading.
      root.querySelector<HTMLButtonElement>('.w-panel-close')!.click();
      expect(dock).toHaveBeenLastCalledWith('closed');
      expect(root.querySelector<HTMLElement>('.w-panel-head')!.hidden).toBe(true);
      expect(root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(true);

      // Reopen payroll before the import resolves: shares the in-flight promise and keeps .w-brief hidden.
      sceneState.openTarget!({ kind: 'facility', facility: 'payroll' });
      expect(state.panelLoads).toBe(1);
      expect(root.querySelector<HTMLElement>('.w-panel-head')!.hidden).toBe(false);
      expect(root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(true);

      gate.resolve();
      await vi.dynamicImportSettled();

      expect(state.panelLoads).toBe(1);
      expect(state.panels).toHaveLength(1);
      expect(state.panels[0].renders).toEqual([]);
      expect(state.panels[0].customHeaders).toHaveLength(1);
      expect(state.panels[0].customHeaders[0].kind).toBe('payroll');
      expect(state.panels[0].body.hidden).toBe(true);
    } finally {
      gate.resolve();
      world.dispose();
    }
  });

  it('cancels mounting cleanly when closed via Escape or disposed before import resolves', async () => {
    // 1. Escape while loading cancels instantiation; subsequent open mounts from cached module.
    const escGate = deferred<void>();
    const escRequested = deferred<void>();
    const escState = mockPanelBundle({ gate: escGate.promise, onPanelLoad: () => escRequested.resolve() });
    const first = await mountTestWorld();
    try {
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      await escRequested.promise;
      const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      document.body.dispatchEvent(esc);
      expect(esc.defaultPrevented).toBe(true);
      expect(first.dock).toHaveBeenLastCalledWith('closed');
      expect(first.root.querySelector<HTMLElement>('.w-panel-head')!.hidden).toBe(true);
      expect(first.root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(true);

      escGate.resolve();
      await vi.dynamicImportSettled();
      expect(escState.panels).toHaveLength(0);
      expect(first.root.querySelector<HTMLElement>('.w-panel-head')!.hidden).toBe(true);

      // Module is now cached, so a later open mounts synchronously without another import.
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      expect(escState.panelLoads).toBe(1);
      expect(escState.panels).toHaveLength(1);
      expect(escState.panels[0].isOpen()).toBe(true);
    } finally {
      escGate.resolve();
      first.world.dispose();
    }

    // 2. dispose() while loading cancels instantiation and drops placeholders cleanly.
    vi.resetModules();
    const disposeGate = deferred<void>();
    const disposeRequested = deferred<void>();
    const disposeState = mockPanelBundle({ gate: disposeGate.promise, onPanelLoad: () => disposeRequested.resolve() });
    const second = await mountTestWorld();
    try {
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      await disposeRequested.promise;
      second.world.dispose();
      expect(second.root.childElementCount).toBe(0);
      expect(second.dock).toHaveBeenLastCalledWith('closed');

      disposeGate.resolve();
      await vi.dynamicImportSettled();
      expect(disposeState.panels).toHaveLength(0);
      expect(second.root.childElementCount).toBe(0);

      // Post-dispose open is a no-op.
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      expect(disposeState.panels).toHaveLength(0);
    } finally {
      disposeGate.resolve();
    }
  });

  it('resets the load promise on failure, avoids spin-retry on repaint, and recovers on retry for brief and custom headers', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});

    // 1. Brief failure -> error + retry inside .w-brief.
    let shouldFail = true;
    const briefState = mockPanelBundle({ shouldFail: () => shouldFail });
    const first = await mountTestWorld();
    try {
      sceneState.openTarget!({ kind: 'person', id: LEAD });
      await vi.dynamicImportSettled();
      expect(briefState.panelLoads).toBe(1);
      expect(briefState.panels).toHaveLength(0);
      expect(warn).toHaveBeenCalledWith('[World] person panel unavailable', expect.any(Error));
      expect(first.root.querySelector('.w-panel-head')?.hasAttribute('aria-busy')).toBe(false);
      expect(first.root.querySelector('.w-brief [role="status"]')).not.toBeNull();
      const retryBtn = first.root.querySelector<HTMLButtonElement>('.w-brief button');
      expect(retryBtn).not.toBeNull();

      // Live repaint while errored must not spin-retry.
      first.world.route('/world');
      paint();
      await vi.dynamicImportSettled();
      expect(briefState.panelLoads).toBe(1);

      shouldFail = false;
      retryBtn!.click();
      await vi.dynamicImportSettled();
      expect(briefState.panelLoads).toBe(2);
      expect(briefState.panels).toHaveLength(1);
      expect(briefState.panels[0].renders).toEqual([{ personId: LEAD, viewMode: 'brief', expanded: false }]);
    } finally {
      first.world.dispose();
    }

    // 2. Payroll custom header failure -> .w-brief stays hidden; retry lives in .w-panel-head.
    vi.resetModules();
    shouldFail = true;
    const customState = mockPanelBundle({ shouldFail: () => shouldFail });
    const second = await mountTestWorld();
    try {
      sceneState.openTarget!({ kind: 'facility', facility: 'payroll' });
      await vi.dynamicImportSettled();
      expect(customState.panelLoads).toBe(1);
      expect(customState.panels).toHaveLength(0);
      expect(second.root.querySelector<HTMLElement>('.w-brief')!.hidden).toBe(true);
      expect(second.root.querySelector('.w-panel-head [role="status"]')).not.toBeNull();
      const retryBtn = second.root.querySelector<HTMLButtonElement>('.w-panel-head button:not(.w-panel-close)');
      expect(retryBtn).not.toBeNull();

      shouldFail = false;
      retryBtn!.click();
      await vi.dynamicImportSettled();
      expect(customState.panelLoads).toBe(2);
      expect(customState.panels).toHaveLength(1);
      expect(customState.panels[0].customHeaders).toHaveLength(1);
      expect(customState.panels[0].customHeaders[0].kind).toBe('payroll');
    } finally {
      second.world.dispose();
    }
  });
});
