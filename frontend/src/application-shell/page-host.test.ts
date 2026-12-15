// @vitest-environment jsdom
/** Workspace chrome landing recovery and mount failure rollback contracts. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

function mountShellDom(): void {
  document.documentElement.removeAttribute('data-landing');
  delete document.body.dataset.workspace;
  document.body.innerHTML = [
    '<a data-workspace-link="chat">Chat</a>',
    '<a data-workspace-link="world">World</a>',
    '<div class="chat-wrapper"></div>',
    '<div class="input-area"></div>',
    '<div id="paperModeContainer"></div>',
  ].join('');
}

let dispose: (() => void) | undefined;

beforeEach(() => {
  vi.resetModules();
  mountShellDom();
  window.history.replaceState(null, '', '/');
});

afterEach(() => {
  dispose?.();
  dispose = undefined;
  document.documentElement.removeAttribute('data-landing');
  delete document.body.dataset.workspace;
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

describe('workspace page host landing recovery', () => {
  it('clears data-landing and falls back to chat when initial #/world load fails, and lets goToWorkspace retry', async () => {
    const pageHost = await import('./page-host');
    window.history.replaceState(null, '', '/#/world');
    document.documentElement.setAttribute('data-landing', 'world');

    let rejectFirst!: (error: Error) => void;
    let calls = 0;
    const loader = vi.fn((page: string) => {
      calls += 1;
      if (calls === 1) {
        return new Promise<void>((_resolve, reject) => { rejectFirst = reject; });
      }
      pageHost.showWorkspace(page as 'world');
      return Promise.resolve();
    });
    const onError = vi.fn();
    const seen: string[] = [];

    dispose = pageHost.installWorkspaceNavigation(loader, onError, page => seen.push(page));

    // Keep pre-paint landing camouflage while the initial office bundle loads.
    expect(document.documentElement.getAttribute('data-landing')).toBe('world');
    expect(document.body.dataset.workspace).toBeUndefined();

    const boom = new Error('world chunk failed');
    rejectFirst(boom);
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith(boom));

    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
    expect(document.body.dataset.workspace).toBe('chat');
    expect(seen.at(-1)).toBe('chat');
    expect(document.querySelector('[data-workspace-link="chat"]')?.getAttribute('aria-current')).toBe('page');

    // Retrying the failed workspace from the same hash must re-run the loader.
    pageHost.goToWorkspace('world');
    await vi.waitFor(() => expect(loader).toHaveBeenCalledTimes(2));
    expect(document.body.dataset.workspace).toBe('world');
    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
  });

  it('rolls back to chat when a workspace loader throws after calling showWorkspace without mounting', async () => {
    const pageHost = await import('./page-host');
    window.history.replaceState(null, '', '/#/world');
    document.documentElement.setAttribute('data-landing', 'world');

    const onError = vi.fn();
    const seen: string[] = [];
    dispose = pageHost.installWorkspaceNavigation(async page => {
      pageHost.showWorkspace(page);
      throw new Error('mountWorld exploded');
    }, onError, page => seen.push(page));

    await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
    expect(document.body.dataset.workspace).toBe('chat');
    expect(pageHost.hasMountedWorkspace('world')).toBe(false);
    expect(seen.at(-1)).toBe('chat');
  });

  it('reveals chat immediately if the user leaves #/world before its initial load finishes', async () => {
    const pageHost = await import('./page-host');
    window.history.replaceState(null, '', '/#/world');
    document.documentElement.setAttribute('data-landing', 'world');

    let rejectWorld!: (error: Error) => void;
    const onError = vi.fn();
    dispose = pageHost.installWorkspaceNavigation(
      () => new Promise<void>((_resolve, reject) => { rejectWorld = reject; }),
      onError,
    );

    window.history.replaceState(null, '', '/#/chat');
    window.dispatchEvent(new window.HashChangeEvent('hashchange'));

    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
    expect(document.body.dataset.workspace).toBe('chat');

    rejectWorld(new Error('late world failure'));
    await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    expect(document.body.dataset.workspace).toBe('chat');
    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
  });

  it('stamps data-workspace="chat" on direct chat boot and clears data-landing on world success', async () => {
    const pageHost = await import('./page-host');
    window.history.replaceState(null, '', '/#/chat');
    dispose = pageHost.installWorkspaceNavigation(async page => {
      pageHost.showWorkspace(page);
    }, error => { throw error; });

    expect(document.body.dataset.workspace).toBe('chat');
    expect(document.querySelector('[data-workspace-link="chat"]')?.getAttribute('aria-current')).toBe('page');

    document.documentElement.setAttribute('data-landing', 'world');
    pageHost.showWorkspace('world');
    expect(document.documentElement.hasAttribute('data-landing')).toBe(false);
    expect(document.body.dataset.workspace).toBe('world');
  });

  it('recognizes #/knowledge as a first-class workspace', async () => {
    const pageHost = await import('./page-host');
    expect(pageHost.workspaceFromPath('knowledge')).toBe('knowledge');
    expect(pageHost.workspaceFromPath('knowledge/search')).toBe('knowledge');
  });
});
