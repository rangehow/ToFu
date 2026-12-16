// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createGlobalRouterEntry, type GlobalRouterPorts } from './global-router';
import type { RouterState } from '../api/router.generated';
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
    const { ports, entry, view } = setup({ ...available, workerModel: 'strong-model' });
    await settle();
    expect(entry.home()).toBe('/data/router/1');
    expect(ports.changed).toHaveBeenCalledTimes(1);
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
    expect(observer.takeRecords().map(record => record.attributeName).sort()).toEqual(['aria-current', 'hidden']);
    entry.refresh();
    expect(observer.takeRecords()).toEqual([]);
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
