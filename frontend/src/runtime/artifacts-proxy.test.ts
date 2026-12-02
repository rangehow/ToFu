// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import proxySource from './sections/artifacts_proxy.js?raw';

function mountProxy(runtimeScope: Record<string, any>) {
  const fn = new Function('runtimeScope', 'document', proxySource);
  fn(runtimeScope, document);
  return runtimeScope.Artifacts;
}

describe('artifacts_proxy lazy facade', () => {
  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('skips loading the artifacts runtime when hasArtifacts is false and hides #convFilesBtn', async () => {
    document.body.innerHTML = '<button id="convFilesBtn" style="display:inline-flex"></button>';
    const loader = vi.fn(async () => {});
    const scope: Record<string, any> = {
      _loadArtifactsRuntime: loader,
      ConversationSurfacePresentation: { isMounted: () => true },
    };
    const proxy = mountProxy(scope);
    const conv = { id: 'conv-empty' };

    await proxy.hydrateConversation(conv, false);
    expect(loader).not.toHaveBeenCalled();
    expect(document.getElementById('convFilesBtn')!.style.display).toBe('none');

    proxy.activateConversation(conv);
    expect(loader).not.toHaveBeenCalled();
  });

  it('loads the artifacts runtime on demand for open() and hasArtifacts !== false, and retries after load failure', async () => {
    const realOpen = vi.fn(async (id: string) => `opened:${id}`);
    const realHydrate = vi.fn(async () => {});
    let shouldFail = true;
    const scope: Record<string, any> = {
      ConversationSurfacePresentation: { isMounted: () => true },
    };
    const loader = vi.fn(async () => {
      if (shouldFail) throw new Error('chunk timeout');
      scope.Artifacts = {
        open: realOpen,
        closePanel: vi.fn(),
        showLibrary: vi.fn(),
        hydrateConversation: realHydrate,
        activateConversation: vi.fn(),
        refreshConversationFiles: vi.fn(),
      };
    });
    scope._loadArtifactsRuntime = loader;

    const proxy = mountProxy(scope);

    // First attempt fails cleanly without poisoning future retries
    await expect(proxy.open('art-1')).rejects.toThrow('chunk timeout');
    expect(loader).toHaveBeenCalledTimes(1);

    // Retry succeeds and swaps runtimeScope.Artifacts to the real implementation
    shouldFail = false;
    await expect(proxy.open('art-1')).resolves.toBe('opened:art-1');
    expect(loader).toHaveBeenCalledTimes(2);
    expect(realOpen).toHaveBeenCalledWith('art-1');
    expect(scope.Artifacts.open).toBe(realOpen);
  });

  it('fences stale hydration calls that race across the lazy chunk load', async () => {
    let resolveLoad!: () => void;
    const realHydrate = vi.fn(async () => {});
    const scope: Record<string, any> = {
      ConversationSurfacePresentation: { isMounted: () => true },
      _loadArtifactsRuntime: vi.fn(
        () =>
          new Promise<void>(resolve => {
            resolveLoad = () => {
              scope.Artifacts = { hydrateConversation: realHydrate };
              resolve();
            };
          }),
      ),
    };
    const proxy = mountProxy(scope);
    const conv = { id: 'conv-race' };

    const first = proxy.hydrateConversation(conv, true);
    const second = proxy.hydrateConversation(conv, false);
    await second;
    resolveLoad();
    await first;

    expect(realHydrate).not.toHaveBeenCalled();
  });
});
