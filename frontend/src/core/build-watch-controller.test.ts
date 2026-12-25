// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest';
import { dismissAllToasts, toast, type ToastHandle } from '../ui';
import { createBuildWatchController } from './build-watch-controller';

afterEach(dismissAllToasts);

it('repeated build pongs preserve the open page and only reload on the notice action', () => {
  document.body.innerHTML = '<textarea>unsent draft</textarea>';
  const reload = vi.fn();
  const unsubscribe = vi.fn();
  let pong!: (buildId: string) => void;
  let notice: ToastHandle | undefined;
  const watcher = createBuildWatchController({
    loadedBuildId: () => 'main-loaded.js',
    subscribeBuildId: listener => { pong = listener; return unsubscribe; },
    showUpdateNotice: buildId => {
      notice?.dismiss();
      if (buildId) notice = toast('New version available', {
        duration: 0, action: { label: 'Reload', onClick: reload },
      });
    },
  });
  watcher.start();
  pong('main-loaded.js');
  pong('invalid');
  expect(notice).toBeUndefined();
  pong('main-next.js');
  const firstNotice = notice!.el;
  pong('main-next.js');
  expect(notice!.el).toBe(firstNotice);
  expect(reload).not.toHaveBeenCalled();
  expect(document.querySelector('textarea')!.value).toBe('unsent draft');

  pong('main-loaded.js');
  expect(firstNotice.isConnected).toBe(false);
  pong('main-next.js');
  notice!.el.querySelector<HTMLButtonElement>('.ui-toast__action')!.click();
  expect(reload).toHaveBeenCalledTimes(1);
  watcher.destroy();
  pong('main-late.js');
  expect(unsubscribe).toHaveBeenCalledTimes(1);
  expect(document.querySelector('.ui-toast')).toBeNull();
});

it('detects Vite manifest lazy-chunk rotation even when main-[hash].js is unchanged', async () => {
  const showUpdateNotice = vi.fn();
  const unsubscribeBuild = vi.fn();
  const unsubscribeManifest = vi.fn();
  let pong!: (buildId: string) => void;
  let triggerCheck!: () => void;

  const manifestV1 = JSON.stringify({
    'frontend/src/main.ts': {
      file: 'assets/main-loaded.js',
      isEntry: true,
      dynamicImports: ['frontend/src/connectivity-banner-host.ts'],
    },
    'frontend/src/connectivity-banner-host.ts': {
      file: 'assets/connectivity-banner-host-AAA111.js',
      isDynamicEntry: true,
    },
  });
  const manifestV2 = JSON.stringify({
    'frontend/src/main.ts': {
      file: 'assets/main-loaded.js',
      isEntry: true,
      dynamicImports: ['frontend/src/connectivity-banner-host.ts'],
    },
    'frontend/src/connectivity-banner-host.ts': {
      file: 'assets/connectivity-banner-host-BBB222.js',
      isDynamicEntry: true,
    },
  });

  let currentBody = manifestV1;
  const fetchManifest = vi.fn(async () => ({ body: currentBody }));

  const watcher = createBuildWatchController({
    loadedBuildId: () => 'main-loaded.js',
    subscribeBuildId: listener => { pong = listener; return unsubscribeBuild; },
    subscribeManifestCheck: listener => { triggerCheck = listener; return unsubscribeManifest; },
    fetchManifest,
    showUpdateNotice,
  });

  watcher.start();
  await vi.waitFor(() => expect(fetchManifest).toHaveBeenCalledTimes(1));
  expect(showUpdateNotice).not.toHaveBeenCalled();

  // Deploy rotates only a lazy chunk; main-loaded.js stays identical.
  currentBody = manifestV2;
  triggerCheck();
  await vi.waitFor(() => expect(showUpdateNotice).toHaveBeenCalledTimes(1));
  const detectedId = showUpdateNotice.mock.calls[0][0];
  expect(typeof detectedId).toBe('string');
  expect(detectedId).not.toBe('main-loaded.js');

  // Push pong still reporting unchanged main-loaded.js must NOT dismiss the manifest notice.
  pong('main-loaded.js');
  expect(showUpdateNotice).toHaveBeenCalledTimes(1);

  // Malformed HTML error response (e.g. proxy 502) must NOT corrupt state or dismiss notice.
  currentBody = '<html><body>502 Bad Gateway</body></html>';
  await watcher.checkManifest();
  expect(showUpdateNotice).toHaveBeenCalledTimes(1);

  // Rollback back to the exact baseline manifest clears the notice.
  currentBody = manifestV1;
  await watcher.checkManifest();
  expect(showUpdateNotice).toHaveBeenCalledTimes(2);
  expect(showUpdateNotice).toHaveBeenLastCalledWith(null);

  watcher.destroy();
  expect(unsubscribeBuild).toHaveBeenCalledTimes(1);
  expect(unsubscribeManifest).toHaveBeenCalledTimes(1);
});

it('immediately flags a newer manifest on boot when its main chunk already differs from loadedBuildId', async () => {
  const showUpdateNotice = vi.fn();
  const fetchManifest = vi.fn(async () => ({
    body: JSON.stringify({
      'frontend/src/main.ts': { file: 'assets/main-newer.js', isEntry: true },
    }),
  }));

  const watcher = createBuildWatchController({
    loadedBuildId: () => 'main-loaded.js',
    subscribeBuildId: () => () => {},
    fetchManifest,
    showUpdateNotice,
  });

  watcher.start();
  await vi.waitFor(() => expect(showUpdateNotice).toHaveBeenCalledTimes(1));
  expect(showUpdateNotice.mock.calls[0][0]).toBeTruthy();
  watcher.destroy();
});

it('detects ETag-only manifest changes and aborts in-flight manifest checks on destroy', async () => {
  const showUpdateNotice = vi.fn();
  let capturedSignal: AbortSignal | undefined;
  let call = 0;
  const fetchManifest = vi.fn(async (signal?: AbortSignal) => {
    call += 1;
    if (call === 1) return { etag: '"v1"' };
    if (call === 2) return { etag: '"v2"' };
    capturedSignal = signal;
    return new Promise<null>(() => {});
  });

  const watcher = createBuildWatchController({
    loadedBuildId: () => 'main-loaded.js',
    subscribeBuildId: () => () => {},
    fetchManifest,
    showUpdateNotice,
  });

  watcher.start();
  await vi.waitFor(() => expect(fetchManifest).toHaveBeenCalledTimes(1));
  expect(showUpdateNotice).not.toHaveBeenCalled();

  await watcher.checkManifest();
  expect(showUpdateNotice).toHaveBeenCalledTimes(1);
  expect(showUpdateNotice.mock.calls[0][0]).toContain('etag:');

  void watcher.checkManifest();
  await vi.waitFor(() => expect(capturedSignal).toBeDefined());
  watcher.destroy();
  expect(capturedSignal?.aborted).toBe(true);
});
