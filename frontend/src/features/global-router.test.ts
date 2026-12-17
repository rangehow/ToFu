// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createGlobalRouterEntry, type GlobalRouterPorts } from './global-router';
import type { RouterState } from '../api/router.generated';
import type { ResourceCharter } from './devices/hub-model';
vi.mock('../i18n', () => ({ t: (key: string, values?: unknown) => key + (values ? JSON.stringify(values) : '') }));

const capabilities = { assign: false as const, sendMessage: false as const, steerSubagent: true };
const available: RouterState = { projectPath: '/data/router/1', conversationId: 'coordinator-router', revision: 1,
  availability: 'available', capabilities, workerModel: '' };
const unbound: RouterState = { ...available, conversationId: '', revision: 0, availability: 'unbound' };

function setup(
  read: RouterState | Error | Promise<RouterState>,
  ensure: RouterState | Error = available,
  extra?: Partial<GlobalRouterPorts>,
) {
  let active = '';
  const ports: GlobalRouterPorts = {
    read: vi.fn(() => (read instanceof Error ? Promise.reject(read) : Promise.resolve(read))),
    ensure: vi.fn(() => (ensure instanceof Error ? Promise.reject(ensure) : Promise.resolve(ensure))),
    open: vi.fn((id: string) => { active = id; }),
    activeConversationId: () => active,
    notifyError: vi.fn(),
    changed: vi.fn(),
    workerModel: {
      read: vi.fn(async () => available),
      write: vi.fn(async (_path: string, model: string | null) => ({ ...available, workerModel: model ?? '' })),
      catalog: { models: () => [{ model_id: 'strong-model' }], visible: () => true, label: (id: string) => id },
    },
    instructions: {
      list: vi.fn(async () => ({ instructions: [], nextCursor: null })),
      pause: vi.fn(), resume: vi.fn(), cancel: vi.fn(),
    },
    ...extra,
  };
  const sidebar = document.createElement('div'), header = document.createElement('div');
  const contributed = document.createElement('details');
  contributed.className = 'contributed-setting';
  document.body.replaceChildren(sidebar, header);
  const entry = createGlobalRouterEntry(ports, { sidebar, header, controls: [contributed] });
  const card = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
  const view = header.querySelector('header')!;
  return { ports, entry, card, view, contributed, setActive: (id: string) => { active = id; } };
}

const settle = () => new Promise(resolve => setTimeout(resolve, 0));

describe('Global Router entry (the main coordinator)', () => {
  it('copies the bound conversation ID without opening or provisioning a conversation', async () => {
    const writeText = vi.fn(async (_value: string) => {});
    const original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    const { ports, entry, card } = setup(available);
    try {
      await settle();
      const copy = card.querySelector<HTMLButtonElement>('[data-coordination-focus="copy-coordinator-id"]')!;
      expect(copy).not.toBeNull();
      expect(copy.getAttribute('aria-label')).toBe('sidebar.copyConvId');
      copy.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
      copy.click();
      await settle();
      expect(writeText).toHaveBeenCalledWith('coordinator-router');
      expect(ports.ensure).not.toHaveBeenCalled();
      expect(ports.open).not.toHaveBeenCalled();

      vi.mocked(ports.ensure).mockResolvedValue({ ...available, conversationId: 'replacement', revision: 2 });
      card.click(); await settle();
      copy.click(); await settle();
      expect(writeText).toHaveBeenLastCalledWith('replacement');
      expect(ports.ensure).toHaveBeenCalledTimes(1);
      entry.destroy();
      copy.click(); await settle();
      expect(writeText).toHaveBeenCalledTimes(2);
    } finally {
      entry.destroy();
      if (original) Object.defineProperty(navigator, 'clipboard', original);
      else Reflect.deleteProperty(navigator, 'clipboard');
    }
  });

  it('offers no copy action before a router binding is available', async () => {
    const { card, entry } = setup(unbound);
    try {
      await settle();
      expect(card.querySelector('[data-coordination-focus="copy-coordinator-id"]:not([hidden])')).toBeNull();
    } finally { entry.destroy(); }
  });

  it('is a coordinator card that names its role, then ensures and opens the router', async () => {
    const { ports, entry, card, view } = setup(unbound);
    // Same card as a project coordinator: mark, label, one-line role, chevron.
    expect(card.getAttribute('role')).toBe('button');
    expect(card.tabIndex).toBe(0);
    expect(card.querySelector('.coordination-leader-mark svg')).not.toBeNull();
    expect(card.querySelector('.coordination-leader-label')!.textContent).toBe('globalRouter.entry');
    expect(card.querySelector('.coordination-leader-meta')!.textContent).toBe('globalRouter.entryMeta');
    expect(card.title).toBe('globalRouter.entryTitle');
    expect(card.querySelector('[data-coordinator-id]')).toBeNull();
    await settle();
    expect(view.hidden).toBe(true);
    expect(entry.conversationId()).toBe('');
    card.click();
    await settle();
    expect(ports.ensure).toHaveBeenCalledTimes(1);
    expect(ports.open).toHaveBeenCalledWith('coordinator-router');
    expect(entry.conversationId()).toBe('coordinator-router');
    expect(view.hidden).toBe(false);
    expect(card.getAttribute('aria-current')).toBe('page');
    // The topbar already names the chat: the header explains it instead of repeating the name.
    expect(view.textContent).not.toContain('globalRouter.entry');
    expect(view.querySelector('.global-router-header-subtitle')!.textContent).toBe('globalRouter.headerSubtitle');
    await vi.dynamicImportSettled();
    expect(view.querySelector('.router-worker-model select')).not.toBeNull();
    expect(view.querySelector<HTMLSelectElement>('.router-worker-model select')!.selectedOptions[0].textContent)
      .toBe('routerWorkerModel.ownerDefault');
  });

  it('opens from the keyboard like the project card', async () => {
    const { ports, card } = setup(available);
    await settle();
    card.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    await settle();
    expect(ports.open).toHaveBeenCalledWith('coordinator-router');
    card.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true }));
    await settle();
    expect(ports.ensure).toHaveBeenCalledTimes(1);
  });

  it('opens a known binding at once and reconciles the ensure in the background', async () => {
    const { ports, card } = setup(available);
    await settle();
    let answer!: (state: RouterState) => void;
    vi.mocked(ports.ensure).mockReturnValue(new Promise(resolve => { answer = resolve; }));
    card.click();
    expect(ports.open).toHaveBeenCalledWith('coordinator-router');
    expect(card.hasAttribute('aria-busy')).toBe(false);
    answer({ ...available, conversationId: 'replacement', revision: 2 });
    await settle();
    expect(ports.open).toHaveBeenLastCalledWith('replacement');
  });

  it('does not pull the owner back when the ensure answers after they navigated away', async () => {
    for (const read of [unbound, available]) {
      const { ports, card, entry, setActive } = setup(read);
      await settle();
      let answer!: (state: RouterState) => void;
      vi.mocked(ports.ensure).mockReturnValue(new Promise(resolve => { answer = resolve; }));
      card.click();
      const opened = vi.mocked(ports.open).mock.calls.length;
      setActive('some-other-chat');
      answer({ ...available, conversationId: 'replacement', revision: 2 });
      await settle();
      expect(ports.open).toHaveBeenCalledTimes(opened);
      expect(entry.conversationId()).toBe('replacement');
      entry.destroy();
    }
  });

  it('identifies only the router conversation from the passive read', async () => {
    const { ports, entry, view, card, setActive } = setup({ ...available, workerModel: 'strong-model' });
    await settle();
    expect(ports.ensure).not.toHaveBeenCalled();
    expect(entry.conversationId()).toBe('coordinator-router');
    setActive('some-other-chat'); entry.refresh();
    expect(view.hidden).toBe(true);
    expect(card.hasAttribute('aria-current')).toBe(false);
    setActive('coordinator-router'); entry.refresh();
    expect(view.hidden).toBe(false);
    await vi.dynamicImportSettled();
    expect(view.textContent).toContain('strong-model');
  });

  it('announces each available ensure, never a passive read or a failed ensure', async () => {
    const ensured = vi.fn();
    const ok = setup(available);
    ok.ports.ensured = ensured;
    await settle();
    expect(ensured).not.toHaveBeenCalled();
    ok.card.click();
    await settle();
    expect(ensured).toHaveBeenCalledTimes(1);
    ok.entry.destroy();
    for (const answer of [new Error('home not writable'), unbound]) {
      const refused = setup(unbound, answer);
      refused.ports.ensured = ensured;
      refused.card.click();
      await settle();
      expect(refused.ports.notifyError).toHaveBeenCalledTimes(1);
      refused.entry.destroy();
    }
    expect(ensured).toHaveBeenCalledTimes(1);
  });

  it('reports failures explicitly and ignores repeated activation while ensuring', async () => {
    const { ports, card } = setup(new Error('offline'), new Error('home not writable'));
    card.click(); card.click();
    expect(card.getAttribute('aria-busy')).toBe('true');
    await settle();
    expect(ports.ensure).toHaveBeenCalledTimes(1);
    expect(ports.open).not.toHaveBeenCalled();
    expect(ports.notifyError).toHaveBeenCalledWith(expect.stringContaining('home not writable'));
    expect(card.hasAttribute('aria-busy')).toBe(false);
    expect(card.hasAttribute('aria-disabled')).toBe(false);
  });

  it('hosts its Worker model and standing instructions before the settings other owners contribute', async () => {
    const { ports, entry, view, setActive } = setup({ ...available, workerModel: 'strong-model' });
    await settle();
    expect(entry.home()).toBe('/data/router/1');
    expect(ports.changed).toHaveBeenCalledTimes(1);
    expect(view.querySelector('.router-worker-model')).toBeNull();
    setActive('coordinator-router'); entry.refresh();
    await vi.dynamicImportSettled();
    expect(view.querySelector('.router-worker-model select')).not.toBeNull();
    // The state already carries the Worker model; the control does not read it again.
    expect(ports.workerModel.read).not.toHaveBeenCalled();
    const select = view.querySelector<HTMLSelectElement>('.router-worker-model select')!;
    expect(select.value).toBe('strong-model');
    select.value = ''; select.dispatchEvent(new Event('change'));
    await settle();
    expect(ports.workerModel.write).toHaveBeenCalledWith('/data/router/1', null);
    expect(ports.instructions.list).not.toHaveBeenCalled();
    expect([...view.children].map(child => child.className)).toEqual([
      'global-router-header-subtitle', 'router-worker-model', 'router-instructions', 'contributed-setting']);
  });

  it('knows the router home from an unbound read without offering router controls', async () => {
    const { ports, entry, view, contributed } = setup(unbound);
    await settle();
    expect(entry.home()).toBe('/data/router/1');
    expect(ports.changed).toHaveBeenCalledTimes(1);
    expect(view.querySelector('.router-worker-model, .router-instructions')).toBeNull();
    expect(contributed.parentElement).toBe(view);
  });

  it('announces a new router conversation, not only a new home, so lists can stop showing it', async () => {
    const { ports, card } = setup(unbound);
    await settle();
    expect(ports.changed).toHaveBeenCalledTimes(1);
    card.click();
    await settle();
    expect(ports.changed).toHaveBeenCalledTimes(2);
    card.click();
    await settle();
    expect(ports.changed).toHaveBeenCalledTimes(2);
  });

  it('repaints on every sidebar refresh without a DOM write unless the active conversation changes', async () => {
    const { entry, card, view, setActive } = setup(available);
    await settle();
    const observer = new MutationObserver(() => undefined);
    for (const node of [card, view]) observer.observe(node, { subtree: true, childList: true, attributes: true, characterData: true });
    for (let event = 0; event < 5; event += 1) entry.refresh();
    expect(observer.takeRecords()).toEqual([]);
    setActive('coordinator-router');
    entry.refresh();
    expect(observer.takeRecords().filter(record => record.type === 'attributes').map(record => record.attributeName).sort())
      .toEqual(['aria-current', 'hidden']);
    await vi.dynamicImportSettled();
    expect(view.querySelector('.router-worker-model')).not.toBeNull();
    observer.takeRecords();
    entry.refresh();
    expect(observer.takeRecords()).toEqual([]);
    setActive(''); entry.refresh();
    observer.takeRecords();
    setActive('coordinator-router'); entry.refresh();
    expect(observer.takeRecords().map(record => record.attributeName).sort()).toEqual(['aria-current', 'hidden']);
    observer.disconnect();
  });

  it('removes its DOM and stops reacting after destroy', async () => {
    const { entry, card, view, contributed, setActive } = setup(available);
    await settle();
    entry.destroy();
    setActive('coordinator-router'); entry.refresh();
    expect(card.isConnected).toBe(false);
    expect(view.isConnected).toBe(false);
    expect(contributed.isConnected).toBe(false);
  });

  it('surfaces live activity on the card when running and restores idle meta cleanly', async () => {
    let live: { label: string; title?: string; streaming?: boolean } | null = {
      label: 'delegate_project_work',
      title: 'delegate_project_work · deepseek-v4.1-flash',
      streaming: true,
    };
    const { entry, card } = setup(available, available, {
      liveActivity: (id) => (id === 'coordinator-router' ? live : null),
    });
    await settle();
    expect(card.dataset.liveBusy).toBe('true');
    expect(card.querySelector('.coordination-leader-meta')?.textContent).toBe('delegate_project_work');
    expect(card.title).toContain('delegate_project_work · deepseek-v4.1-flash');
    live = null;
    entry.refresh();
    expect(card.hasAttribute('data-live-busy')).toBe(false);
    expect(card.querySelector('.coordination-leader-meta')?.getAttribute('data-i18n')).toBe('globalRouter.entryMeta');
  });
});


it('does not let an older passive unbound read erase a successfully ensured main coordinator', async () => {
  let finish!: (value: RouterState) => void;
  const old = new Promise<RouterState>(resolve => { finish = resolve; });
  const { card, entry, view } = setup(old);
  try {
    card.click(); await settle();
    expect(entry.conversationId()).toBe('coordinator-router');
    expect(view.hidden).toBe(false);
    finish(unbound); await settle();
    console.info('synthetic-router-order', JSON.stringify({ id: entry.conversationId(), headerHidden: view.hidden }));
    expect(entry.conversationId()).toBe('coordinator-router');
    expect(view.hidden).toBe(false);
  } finally { entry.destroy(); finish(unbound); }
});

it('retries passive router discovery via recover() after a transient boot read failure', async () => {
  const { ports, entry, view, setActive } = setup(new Error('boot race'));
  const readMock = vi.mocked(ports.read);
  try {
    await settle();
    expect(entry.home()).toBe('');
    expect(entry.conversationId()).toBe('');
    readMock.mockResolvedValueOnce(available);
    entry.recover();
    await settle();
    expect(entry.home()).toBe('/data/router/1');
    expect(entry.conversationId()).toBe('coordinator-router');
    setActive('coordinator-router');
    entry.refresh();
    expect(view.hidden).toBe(false);
    // Calling recover() once home is known is a no-op (zero extra fetches).
    const callsAfterRecover = readMock.mock.calls.length;
    entry.recover();
    await settle();
    expect(readMock.mock.calls.length).toBe(callsAfterRecover);
  } finally { entry.destroy(); }
});

it('lazily loads Worker model and resource charter only when available and active, and fences stale loads', async () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
  const releases: Array<() => void> = [];
  const makeGate = () => {
    let release!: () => void;
    const promise = new Promise<void>(resolve => { release = resolve; });
    releases.push(release);
    return { promise, release };
  };
  const sampleCharter: ResourceCharter = {
    schema: 'tofu.resource-charter/v1',
    scope: 'project:/data/router/1',
    strategy: 'balanced',
    allow_free_external_workers: true,
    auto_fallback_on_free_failure: true,
    worker_grants: {
      compute: true,
      storage: true,
      network: true,
      isolated_browser: true,
      desktop_nodes: [],
      personal_browser_domains: [],
    },
    updated_at_ms: 0,
  };
  const charterPorts = {
    read: vi.fn(async () => ({ charter: sampleCharter, inherited_from_global: false })),
    write: vi.fn(async () => ({ charter: sampleCharter, inherited_from_global: false })),
  };
  const mountFresh = (
    createFresh: typeof createGlobalRouterEntry,
    read: RouterState | Promise<RouterState>,
    initialActive = '',
    ensure: RouterState = available,
    withCharter = true,
  ) => {
    let active = initialActive;
    const ports: GlobalRouterPorts = {
      read: vi.fn(() => Promise.resolve(read)),
      ensure: vi.fn(() => Promise.resolve(ensure)),
      open: vi.fn((id: string) => { active = id; }),
      activeConversationId: () => active,
      notifyError: vi.fn(),
      workerModel: {
        read: vi.fn(async () => available),
        write: vi.fn(async () => available),
        catalog: { models: () => [], visible: () => true, label: (id: string) => id },
      },
      ...(withCharter ? { resourceCharter: charterPorts } : {}),
      instructions: {
        list: vi.fn(async () => ({ instructions: [], nextCursor: null })),
        pause: vi.fn(), resume: vi.fn(), cancel: vi.fn(),
      },
    };
    const sidebar = document.createElement('div'), header = document.createElement('div');
    const contributed = document.createElement('details');
    contributed.className = 'contributed-setting';
    document.body.replaceChildren(sidebar, header);
    const entry = createFresh(ports, { sidebar, header, controls: [contributed] });
    const card = sidebar.querySelector<HTMLElement>('.coordination-leader')!;
    const view = header.querySelector('header')!;
    return { ports, entry, card, view, setActive: (id: string) => { active = id; } };
  };
  const installMocks = async (options?: { rejectWorker?: boolean; rejectCharter?: boolean }) => {
    vi.resetModules();
    let gateActive = false;
    const gate = makeGate();
    const loads = { workerModel: 0, resourceCharter: 0 };
    const createdWorker: Array<{ path: string; workerModel: string }> = [];
    const createdCharter: string[] = [];
    const destroyedWorker: string[] = [];
    const destroyedCharter: string[] = [];
    vi.doMock('./router-worker-model', async () => {
      loads.workerModel += 1;
      if (gateActive) await gate.promise;
      if (options?.rejectWorker) throw new Error('worker chunk unavailable');
      return {
        createRouterWorkerModel: (_ports: unknown, path: string, initial?: RouterState) => {
          createdWorker.push({ path, workerModel: initial?.workerModel ?? '' });
          const el = document.createElement('div');
          el.className = 'router-worker-model';
          el.dataset.path = path;
          return { el, path, update() {}, destroy() { destroyedWorker.push(path); el.remove(); } };
        },
      };
    });
    vi.doMock('./router-resource-charter', async () => {
      loads.resourceCharter += 1;
      if (gateActive) await gate.promise;
      if (options?.rejectCharter) throw new Error('charter chunk unavailable');
      return {
        createRouterResourceCharter: (path: string) => {
          createdCharter.push(path);
          const el = document.createElement('div');
          el.className = 'router-resource-charter';
          el.dataset.path = path;
          return { el, path, destroy() { destroyedCharter.push(path); el.remove(); } };
        },
      };
    });
    const { createGlobalRouterEntry: createFresh } = await import('./global-router');
    gateActive = true;
    return { createFresh, gate, loads, createdWorker, createdCharter, destroyedWorker, destroyedCharter };
  };

  try {
    // 1. No dynamic import while unadopted, unbound, or hidden; mounts in order once active.
    const basic = await installMocks();
    let resolveRead!: (value: RouterState) => void;
    const pending = mountFresh(basic.createFresh, new Promise(resolve => { resolveRead = resolve; }), available.conversationId);
    expect(basic.loads).toEqual({ workerModel: 0, resourceCharter: 0 });
    pending.entry.refresh();
    await settle();
    expect(basic.loads).toEqual({ workerModel: 0, resourceCharter: 0 });
    resolveRead(unbound);
    await settle();
    expect(basic.loads).toEqual({ workerModel: 0, resourceCharter: 0 });
    pending.entry.destroy();

    const hidden = mountFresh(basic.createFresh, available, '');
    await settle();
    hidden.setActive('other'); hidden.entry.refresh(); hidden.entry.refresh();
    await settle();
    expect(basic.loads).toEqual({ workerModel: 0, resourceCharter: 0 });
    expect(hidden.view.querySelector('.router-worker-model, .router-resource-charter')).toBeNull();

    hidden.setActive(available.conversationId);
    hidden.entry.refresh();
    hidden.entry.refresh();
    await vi.waitFor(() => expect(basic.loads).toEqual({ workerModel: 1, resourceCharter: 1 }));
    basic.gate.release();
    await vi.waitFor(() => {
      expect(hidden.view.querySelector('.router-worker-model')).not.toBeNull();
      expect(hidden.view.querySelector('.router-resource-charter')).not.toBeNull();
    });
    expect([...hidden.view.children].map(child => child.className)).toEqual([
      'global-router-header-subtitle',
      'router-worker-model',
      'router-resource-charter',
      'router-instructions',
      'contributed-setting',
    ]);
    expect(basic.createdWorker).toEqual([{ path: '/data/router/1', workerModel: '' }]);
    expect(basic.createdCharter).toEqual(['/data/router/1']);
    hidden.entry.destroy();

    // 2. Does not import router-resource-charter when no resourceCharter port is supplied.
    const noCharter = await installMocks();
    noCharter.gate.release();
    const withoutPort = mountFresh(noCharter.createFresh, available, available.conversationId, available, false);
    await vi.waitFor(() => expect(withoutPort.view.querySelector('.router-worker-model')).not.toBeNull());
    expect(noCharter.loads).toEqual({ workerModel: 1, resourceCharter: 0 });
    withoutPort.entry.destroy();

    // 3. Stale destroy while loading never instantiates either control.
    const disposed = await installMocks();
    const doomed = mountFresh(disposed.createFresh, available, available.conversationId);
    await vi.waitFor(() => expect(disposed.loads).toEqual({ workerModel: 1, resourceCharter: 1 }));
    doomed.entry.destroy();
    disposed.gate.release();
    await settle();
    expect(disposed.createdWorker).toEqual([]);
    expect(disposed.createdCharter).toEqual([]);

    // 4. Hiding before imports settle fences the mount; returning mounts from cached factories.
    const away = await installMocks();
    const nav = mountFresh(away.createFresh, available, available.conversationId);
    await vi.waitFor(() => expect(away.loads).toEqual({ workerModel: 1, resourceCharter: 1 }));
    nav.setActive('other'); nav.entry.refresh();
    away.gate.release();
    await settle();
    expect(away.createdWorker).toEqual([]);
    expect(away.createdCharter).toEqual([]);
    nav.setActive(available.conversationId); nav.entry.refresh();
    expect(away.createdWorker).toEqual([{ path: '/data/router/1', workerModel: '' }]);
    expect(away.createdCharter).toEqual(['/data/router/1']);
    expect(away.loads).toEqual({ workerModel: 1, resourceCharter: 1 });
    nav.entry.destroy();

    // 5. Re-adopt while loading skips the superseded state; later re-adopt destroys previous controls.
    const readopt = await installMocks();
    const second: RouterState = { ...available, projectPath: '/data/router/2', conversationId: 'c2', workerModel: 'm2' };
    const third: RouterState = { ...available, projectPath: '/data/router/3', conversationId: 'c3', workerModel: 'm3' };
    const swapping = mountFresh(readopt.createFresh, { ...available, workerModel: 'm1' }, available.conversationId, second);
    await vi.waitFor(() => expect(readopt.loads).toEqual({ workerModel: 1, resourceCharter: 1 }));
    swapping.card.click();
    await vi.waitFor(() => expect(swapping.entry.conversationId()).toBe('c2'));
    readopt.gate.release();
    await vi.waitFor(() => expect(readopt.createdWorker).toEqual([{ path: '/data/router/2', workerModel: 'm2' }]));
    expect(readopt.createdCharter).toEqual(['/data/router/2']);
    expect([...swapping.view.children].map(child => child.className)).toEqual([
      'global-router-header-subtitle',
      'router-worker-model',
      'router-resource-charter',
      'router-instructions',
      'contributed-setting',
    ]);
    vi.mocked(swapping.ports.ensure).mockResolvedValueOnce(third);
    swapping.card.click();
    await vi.waitFor(() => expect(swapping.entry.conversationId()).toBe('c3'));
    expect(readopt.destroyedWorker).toEqual(['/data/router/2']);
    expect(readopt.destroyedCharter).toEqual(['/data/router/2']);
    expect(readopt.createdWorker.map(item => item.path)).toEqual(['/data/router/2', '/data/router/3']);
    expect(readopt.createdCharter).toEqual(['/data/router/2', '/data/router/3']);
    swapping.entry.destroy();

    // 6. Re-adopt to unbound while loading mounts nothing.
    const cleared = await installMocks();
    const clearing = mountFresh(cleared.createFresh, available, available.conversationId, unbound);
    await vi.waitFor(() => expect(cleared.loads).toEqual({ workerModel: 1, resourceCharter: 1 }));
    clearing.card.click();
    await vi.waitFor(() => expect(clearing.entry.conversationId()).toBe(''));
    cleared.gate.release();
    await settle();
    expect(cleared.createdWorker).toEqual([]);
    expect(cleared.createdCharter).toEqual([]);
    clearing.entry.destroy();

    // 7. Per-import rejections warn cleanly without unhandled rejections or blocking the sibling control.
    warn.mockClear();
    const failWorker = await installMocks({ rejectWorker: true });
    failWorker.gate.release();
    const partialA = mountFresh(failWorker.createFresh, available, available.conversationId);
    await vi.waitFor(() => expect(partialA.view.querySelector('.router-resource-charter')).not.toBeNull());
    expect(partialA.view.querySelector('.router-worker-model')).toBeNull();
    expect(warn).toHaveBeenCalledWith('[GlobalRouter] worker model control unavailable', expect.any(Error));
    const warnsAfterFirst = warn.mock.calls.length;
    partialA.entry.refresh(); partialA.entry.refresh(); partialA.entry.refresh();
    await settle();
    expect(warn.mock.calls.length).toBe(warnsAfterFirst);
    partialA.entry.destroy();

    warn.mockClear();
    const failCharter = await installMocks({ rejectCharter: true });
    failCharter.gate.release();
    const partialB = mountFresh(failCharter.createFresh, available, available.conversationId);
    await vi.waitFor(() => expect(partialB.view.querySelector('.router-worker-model')).not.toBeNull());
    expect(partialB.view.querySelector('.router-resource-charter')).toBeNull();
    expect(warn).toHaveBeenCalledWith('[GlobalRouter] resource charter control unavailable', expect.any(Error));
    partialB.entry.destroy();
  } finally {
    for (const release of releases) release();
    vi.doUnmock('./router-worker-model');
    vi.doUnmock('./router-resource-charter');
    warn.mockRestore();
  }
}, 15_000);
