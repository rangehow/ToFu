// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ApiTransport } from '../../api/transport';
import type { OpenTarget } from './scene';
import { fixtureLive, type FixtureSnapshot } from './preview/fixture';
import { readOnlyTransport } from './live';
import { renderText } from './text';
import { LEAD, PROJECT, assignmentReported, memberRunning, progressOverdue, reportProgress, teamPage } from './testing/recorded';

const lazyState = vi.hoisted(() => ({
  openTarget: null as ((target: OpenTarget) => void) | null,
  showcaseModuleLoads: 0,
  showcaseCreates: [] as Array<{ projectPath: string; variant: string; destroyed: boolean }>,
  drawerModuleLoads: 0,
  drawerCreates: 0,
  drawerReady: null as (() => void) | null,
  showcaseReady: null as (() => void) | null,
}));

vi.mock('./office', () => ({
  createOffice: (ports: { open(target: OpenTarget): void }) => {
    lazyState.openTarget = ports.open;
    return {
      element: document.createElement('div'), update: () => {}, walk: () => {}, select: () => {}, restoreFocus: () => {},
      resize: () => {}, setInsets: () => {}, destroy: () => {}, documentCounts: () => ({ reports: 0, deliverables: 0 }),
    };
  },
}));

vi.mock('../paper/project-paper-showcase', () => {
  lazyState.showcaseModuleLoads += 1;
  return {
    createProjectPaperShowcase: (opts: { projectPath: string; variant: string }) => {
      const record = { projectPath: opts.projectPath, variant: opts.variant, destroyed: false };
      lazyState.showcaseCreates.push(record);
      lazyState.showcaseReady?.();
      const el = document.createElement('section');
      el.className = 'paper-project-showcase';
      el.dataset.projectPath = opts.projectPath;
      return {
        el,
        setProjectPath(next: string) { record.projectPath = next; el.dataset.projectPath = next; },
        setExpanded() {},
        refresh() {},
        destroy() { record.destroyed = true; el.remove(); },
      };
    },
  };
});

vi.mock('./drawers', async importOriginal => {
  lazyState.drawerModuleLoads += 1;
  const actual = await importOriginal<typeof import('./drawers')>();
  return {
    ...actual,
    createOfficeDrawer: (...args: Parameters<typeof actual.createOfficeDrawer>) => {
      lazyState.drawerCreates += 1;
      const instance = actual.createOfficeDrawer(...args);
      lazyState.drawerReady?.();
      return instance;
    },
  };
});

describe('owner-facing text projection', () => {
  it('builds structure from markdown and never interprets markup', () => {
    const root = document.createElement('div');
    renderText('**Only you** can `hope chpr`\n\n- one <img src=x onerror=alert(1)>\n- two\n\n2. second\n3. third\n\n```\n<script>x</script>\n```', root);
    expect(root.querySelector('strong')?.textContent).toBe('Only you');
    expect(root.querySelector('code')?.textContent).toBe('hope chpr');
    expect([...root.querySelectorAll('ul > li')].map(item => item.textContent)).toEqual(['one <img src=x onerror=alert(1)>', 'two']);
    expect((root.querySelector('ol') as HTMLOListElement).start).toBe(2);
    expect(root.querySelector('pre')?.textContent).toBe('<script>x</script>');
    expect(root.querySelector('img, script')).toBeNull();
  });
});

describe('read-only transport', () => {
  it('refuses every non-GET before it reaches the network and forwards GETs unchanged', async () => {
    class FakeError extends Error { constructor(message: string, readonly detail: Record<string, unknown>) { super(message); } }
    const request = vi.fn(async () => ({ ok: true }));
    const guarded = readOnlyTransport({ request, ApiError: FakeError } as unknown as ApiTransport);
    await expect(guarded.request('/api/v4/project/coordination/reports/read', { method: 'POST', json: {} })).rejects.toMatchObject({ detail: { code: 'read_only' } });
    await expect(guarded.request('/api/v4/folders', { method: 'delete' })).rejects.toBeInstanceOf(FakeError);
    expect(request).not.toHaveBeenCalled();
    await expect(guarded.request('/api/v4/folders', {})).resolves.toEqual({ ok: true });
    expect(request).toHaveBeenCalledWith('/api/v4/folders', {});
  });
});

describe('mountWorld lazy panel showcase and drawer loading', () => {
  const frames: FrameRequestCallback[] = [];
  const paint = () => { for (const frame of frames.splice(0)) frame(0); };

  beforeEach(() => {
    frames.length = 0;
    lazyState.openTarget = null;
    lazyState.showcaseCreates.length = 0;
    lazyState.drawerCreates = 0;
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => frames.push(cb));
    vi.stubGlobal('cancelAnimationFrame', () => {});
  });

  afterEach(() => {
    lazyState.drawerReady = null;
    lazyState.showcaseReady = null;
    vi.unstubAllGlobals();
    document.body.replaceChildren();
  });

  it('keeps project-paper-showcase and drawers unloaded until opening a project brief or payroll/desk', async () => {
    const { mountWorld } = await import('./app');
    const root = document.createElement('div');
    document.body.append(root);
    const snapshot: FixtureSnapshot = {
      capturedAt: 1794533400000,
      teams: [{
        kind: 'project', key: PROJECT, name: 'tofu', color: '#58b7a8', leadId: LEAD, order: 0,
        team: teamPage(memberRunning), assignments: [assignmentReported], progress: progressOverdue,
        reports: reportProgress, questionTurns: [],
      }],
    };
    const world = mountWorld(root, {
      openConversation() {}, openQuestion() {}, answerPorts: () => undefined,
      downloadUrl: id => id, confirmDefault: async () => {}, dock() {}, classic() {}, push: null,
    }, { now: () => 1794533400000, live: onChange => fixtureLive(snapshot, onChange) });
    try {
      paint();
      expect(lazyState.showcaseModuleLoads).toBe(0);
      expect(lazyState.showcaseCreates).toHaveLength(0);
      expect(lazyState.drawerModuleLoads).toBe(0);
      expect(lazyState.drawerCreates).toBe(0);
      const placeholder = root.querySelector<HTMLElement>('.w-drawer')!;
      expect(placeholder).not.toBeNull();
      expect(placeholder.hidden).toBe(true);
      expect(placeholder.childElementCount).toBe(0);

      // Opening payroll loads and instantiates the drawer on demand without loading the paper showcase.
      const drawerReady = new Promise<void>(resolve => { lazyState.drawerReady = resolve; });
      lazyState.openTarget!({ kind: 'facility', facility: 'payroll' });
      paint();
      await drawerReady;
      expect(lazyState.drawerCreates).toBe(1);
      expect(lazyState.drawerModuleLoads).toBe(1);
      expect(root.querySelector<HTMLElement>('.w-drawer')!.hidden).toBe(false);
      expect(lazyState.showcaseModuleLoads).toBe(0);

      // Opening a project person's brief loads and mounts the paper showcase lazily.
      const showcaseReady = new Promise<void>(resolve => { lazyState.showcaseReady = resolve; });
      lazyState.openTarget!({ kind: 'person', id: LEAD });
      paint();
      await showcaseReady;
      expect(lazyState.showcaseCreates).toHaveLength(1);
      expect(lazyState.showcaseModuleLoads).toBe(1);
      const mounted = root.querySelector<HTMLElement>('.w-brief .paper-project-showcase');
      expect(mounted).not.toBeNull();
      expect(mounted?.dataset.projectPath).toBe(PROJECT);
    } finally {
      world.dispose();
    }
    expect(lazyState.showcaseCreates[0]?.destroyed).toBe(true);
  });

  it('guards against mounting a stale paper showcase when closed before the dynamic import resolves', async () => {
    vi.resetModules();
    let gateActive = false;
    let releaseImport!: () => void;
    const importGate = new Promise<void>(resolve => { releaseImport = resolve; });
    const created: Array<{ destroyed: boolean }> = [];
    let loads = 0;
    vi.doMock('../paper/project-paper-showcase', async () => {
      loads += 1;
      if (gateActive) await importGate;
      return {
        createProjectPaperShowcase: () => {
          const rec = { destroyed: false };
          created.push(rec);
          return { el: document.createElement('section'), setProjectPath() {}, setExpanded() {}, refresh() {}, destroy() { rec.destroyed = true; } };
        },
      };
    });
    try {
      const { createPanel } = await import('./panel');
      expect(loads).toBe(0);
      gateActive = true;
      const panel = createPanel({
        close() {}, conversation() {}, answerPorts: () => undefined, answerInChat() {}, answered() {},
        open() {}, downloadUrl: id => id, more() {}, retry() {}, cancel() {}, confirmDefault: async () => {},
      });
      document.body.append(panel.head, panel.body);
      panel.render({
        person: { id: LEAD, role: 'lead', name: 'Lead', detail: '', team: PROJECT, model: 'coordinator', state: 'idle', emphasis: null, assignment: null },
        lead: { kind: 'none' }, decisions: [], overdue: [], task: '', steps: [], checks: [],
        review: null, delivery: null, board: null,
        journal: { status: 'ok', days: [], files: [], more: false, loadingMore: false, error: '' },
      }, { team: '', color: '#58b7a8', state: 'idle', tone: 'idle', isProject: true }, 0);
      panel.hide();
      releaseImport();
      await vi.dynamicImportSettled();
      expect(loads).toBe(1);
      expect(created).toHaveLength(0);
    } finally {
      releaseImport?.();
      vi.doUnmock('../paper/project-paper-showcase');
    }
  }, 15_000);

  it('guards against mounting a stale drawer when closed or disposed before import resolves, and retries after load failure', async () => {
    vi.resetModules();
    let gateActive = false;
    let releaseDrawer!: () => void;
    const drawerGate = new Promise<void>(resolve => { releaseDrawer = resolve; });
    let signalDrawerLoad!: () => void;
    const drawerRequested = new Promise<void>(resolve => { signalDrawerLoad = resolve; });
    let loads = 0;
    let created = 0;
    vi.doMock('./drawers', async () => {
      loads += 1;
      signalDrawerLoad();
      if (gateActive) await drawerGate;
      return {
        createOfficeDrawer: () => {
          created += 1;
          const el = document.createElement('section');
          el.className = 'w-drawer';
          el.dataset.mounted = 'true';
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
      };
    });
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    try {
      const { mountWorld } = await import('./app');
      expect(loads).toBe(0);
      gateActive = true;
      const root = document.createElement('div');
      document.body.append(root);
      const snapshot: FixtureSnapshot = {
        capturedAt: 1794533400000,
        teams: [{
          kind: 'project', key: PROJECT, name: 'tofu', color: '#58b7a8', leadId: LEAD, order: 0,
          team: teamPage(memberRunning), assignments: [assignmentReported], progress: progressOverdue,
          reports: reportProgress, questionTurns: [],
        }],
      };
      const world = mountWorld(root, {
        openConversation() {}, openQuestion() {}, answerPorts: () => undefined,
        downloadUrl: id => id, confirmDefault: async () => {}, dock() {}, classic() {}, push: null,
      }, { now: () => 1794533400000, live: onChange => fixtureLive(snapshot, onChange) });
      paint();
      expect(loads).toBe(0);
      lazyState.openTarget!({ kind: 'facility', facility: 'payroll' });
      await drawerRequested;
      expect(loads).toBe(1);
      // Close via Escape while loading: placeholder hides and resolving import must not mount.
      document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
      expect(root.querySelector<HTMLElement>('.w-drawer')!.hidden).toBe(true);
      releaseDrawer();
      await vi.dynamicImportSettled();
      expect(created).toBe(0);
      world.dispose();

      // Failed import exposes an explicit error + retry without auto-retrying on repaint, then mounts on retry.
      vi.resetModules();
      let shouldFail = true;
      let retryLoads = 0;
      let retryCreated = 0;
      vi.doMock('./drawers', async () => {
        retryLoads += 1;
        if (shouldFail) throw new Error('drawer chunk offline');
        return {
          createOfficeDrawer: () => {
            retryCreated += 1;
            const el = document.createElement('section');
            el.className = 'w-drawer';
            el.dataset.mounted = 'true';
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
        };
      });
      const { mountWorld: mountRetryWorld } = await import('./app');
      const retryRoot = document.createElement('div');
      document.body.append(retryRoot);
      const retryWorld = mountRetryWorld(retryRoot, {
        openConversation() {}, openQuestion() {}, answerPorts: () => undefined,
        downloadUrl: id => id, confirmDefault: async () => {}, dock() {}, classic() {}, push: null,
      }, { now: () => 1794533400000, live: onChange => fixtureLive(snapshot, onChange) });
      try {
        paint();
        expect(retryLoads).toBe(0);
        lazyState.openTarget!({ kind: 'facility', facility: 'payroll' });
        await vi.dynamicImportSettled();
        const retryBtn = retryRoot.querySelector<HTMLButtonElement>('.w-drawer button');
        expect(retryBtn).not.toBeNull();
        expect(retryRoot.querySelector('.w-drawer [role="status"]')).not.toBeNull();
        expect(warn).toHaveBeenCalledWith('[World] office drawer unavailable', expect.any(Error));
        expect(retryLoads).toBe(1);
        expect(retryCreated).toBe(0);

        // Live repaint while errored must not spin-retry.
        retryWorld.route('/world');
        paint();
        await vi.dynamicImportSettled();
        expect(retryLoads).toBe(1);

        // Explicit retry loads and mounts the drawer.
        shouldFail = false;
        retryBtn!.click();
        await vi.dynamicImportSettled();
        expect(retryCreated).toBe(1);
        expect(retryRoot.querySelector<HTMLElement>('.w-drawer[data-mounted="true"]')?.hidden).toBe(false);
      } finally {
        retryWorld.dispose();
      }
    } finally {
      releaseDrawer?.();
      vi.doUnmock('./drawers');
      warn.mockRestore();
    }
  }, 15_000);
});
