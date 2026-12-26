// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AvailabilitySchedule } from './availability-monitor-ports';
import {
  AUTH_EXPIRED_BANNER_ID,
  CONNECTIVITY_HOST_ID,
  showAuthExpiredBannerFallback,
} from './connectivity-banner-fallback';

function createFakeSchedule() {
  let now = 1_000;
  let nextId = 1;
  const timers = new Map<number, { fn: () => void; delay: number; interval: boolean }>();
  const port: AvailabilitySchedule = {
    now: () => now,
    setTimeout(fn, delay) {
      const id = nextId++;
      timers.set(id, { fn, delay, interval: false });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    setInterval(fn, delay) {
      const id = nextId++;
      timers.set(id, { fn, delay, interval: true });
      return id;
    },
    clearInterval(id) { timers.delete(id); },
  };
  return {
    port,
    advance(ms: number) { now += ms; },
    fire(delay: number): boolean {
      for (const [id, entry] of [...timers]) {
        if (entry.delay !== delay) continue;
        if (!entry.interval) timers.delete(id);
        entry.fn();
        return true;
      }
      return false;
    },
  };
}

const flushMicrotasks = async () => {
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
};

describe('connectivity banner dynamic import failure resilience', () => {
  afterEach(() => {
    vi.doUnmock('./connectivity-banner-host');
    vi.resetModules();
    vi.restoreAllMocks();
    document.body.innerHTML = '';
    document.title = '';
  });

  it('keeps the backend offline banner visible via inline fallback when connectivity-banner-host chunk rotated', async () => {
    vi.resetModules();
    const chunkError = new TypeError(
      'Failed to fetch dynamically imported module: https://app.example/static/vite/assets/connectivity-banner-host-OLD123.js',
    );
    vi.doMock('./connectivity-banner-host', () => Promise.reject(chunkError));

    const {
      createFeatureLoadRecovery,
      installFeatureLoadRecovery,
    } = await import('./core/feature-load-recovery');
    const offerReload = vi.fn();
    const uninstallRecovery = installFeatureLoadRecovery(createFeatureLoadRecovery({
      now: () => 10_000,
      readValue: () => null,
      writeValue: () => {},
      removeValue: () => {},
      offerReload,
      reload: vi.fn(),
    }));

    try {
      const { createBackendAvailabilityMonitor } = await import('./backend-availability-monitor');
      const schedule = createFakeSchedule();
      const warn = vi.fn();
      const pushListeners = new Set<(reading: { connected: boolean; everConnected: boolean; downReason: string }) => void>();
      let healthy = false;

      const monitor = createBackendAvailabilityMonitor({
        document,
        browserEvents: new EventTarget(),
        schedule: schedule.port,
        log: { debug: () => {}, info: () => {}, warn, error: () => {} },
        offlineIconHtml: () => '!',
        isVisible: () => true,
        isNetworkOnline: () => true,
        probeHealth: async () => ({ ok: healthy, status: healthy ? 200 : 503 }),
        subscribePushReading: (listener) => {
          pushListeners.add(listener as never);
          return () => pushListeners.delete(listener as never);
        },
        subscribePushReconnect: () => () => {},
        nudgePushConnection: () => {},
        probeStuckStreams: () => {},
        recoverOfflineConversations: () => {},
        revalidateOnResume: () => {},
        notifyRecovery: () => {},
        copy: {
          backendOfflineTitle: () => 'Server unavailable',
          backendOfflineDescription: (s) => `Retrying every ${s}s`,
          networkOfflineTitle: () => 'Network offline',
          networkOfflineDescription: () => 'Check connection',
          offlineElapsed: (d) => `Offline ${d}`,
          retryNow: () => 'Retry now',
          reloadPage: () => 'Reload page',
          snooze: () => 'Snooze',
          restoredTitle: () => 'Restored',
          restoredDescription: () => 'Syncing',
          backendTitlePrefix: () => '[Offline]',
          networkTitlePrefix: () => '[No net]',
        },
      });

      monitor.start();
      for (const listener of pushListeners) {
        listener({ connected: false, everConnected: true, downReason: 'dropped' });
      }
      await flushMicrotasks();
      expect(schedule.fire(4_000)).toBe(true);
      await flushMicrotasks();
      expect(monitor.snapshot().phase).toBe('offline');

      await vi.waitFor(() => {
        expect(document.getElementById('backend-offline-banner')).not.toBeNull();
      });
      const host = document.getElementById(CONNECTIVITY_HOST_ID);
      const banner = document.getElementById('backend-offline-banner');
      expect(host).not.toBeNull();
      expect(banner?.parentElement).toBe(host);
      expect(banner?.textContent).toContain('Server unavailable');
      expect(banner?.textContent).toContain('Reload page');
      expect(warn).toHaveBeenCalledWith(
        expect.stringContaining('connectivity banner host load failed'),
        expect.any(Error),
      );
      expect(offerReload).toHaveBeenCalledTimes(1);

      // Elapsed counter stays live on the fallback-mounted banner.
      schedule.advance(5_000);
      expect(schedule.fire(1_000)).toBe(true);
      expect(banner?.textContent).toContain('Offline 5s');

      // Recovery cleanly removes both the fallback banner and empty host.
      healthy = true;
      monitor.probeNow();
      await vi.waitFor(() => expect(monitor.snapshot().phase).toBe('online'));
      expect(document.getElementById('backend-offline-banner')).toBeNull();
      expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();

      monitor.destroy();
    } finally {
      uninstallRecovery();
    }
  });

  it('keeps the storage warning banner visible via inline fallback when connectivity-banner-host import fails', async () => {
    vi.resetModules();
    const chunkError = new TypeError(
      'Failed to fetch dynamically imported module: https://app.example/static/vite/assets/connectivity-banner-host-OLD123.js',
    );
    vi.doMock('./connectivity-banner-host', () => Promise.reject(chunkError));

    const { createStorageAvailabilityMonitor } = await import('./storage-availability-monitor');
    const schedule = createFakeSchedule();
    const warn = vi.fn();
    let ready = false;

    const monitor = createStorageAvailabilityMonitor({
      document,
      schedule: schedule.port,
      log: { debug: () => {}, info: () => {}, warn, error: () => {} },
      warningIconHtml: () => '!',
      isVisible: () => true,
      probeHealth: async () => ({
        ok: true,
        status: 200,
        json: async () => ({ storage: { ready } }),
      }),
      copy: {
        unavailableTitle: () => 'Storage unavailable',
        unavailableDescription: () => 'Writes paused',
        unavailableSince: () => '12:00',
        restartRequired: () => 'Restart needed',
        dismiss: () => 'Dismiss',
      },
    });

    monitor.reportUnavailable('sidecar_fenced');
    await vi.waitFor(() => {
      expect(document.getElementById('storage-warning-banner')).not.toBeNull();
    });
    const banner = document.getElementById('storage-warning-banner');
    expect(banner?.parentElement?.id).toBe(CONNECTIVITY_HOST_ID);
    expect(banner?.textContent).toContain('Storage unavailable');
    expect(banner?.textContent).toContain('sidecar_fenced');
    expect(warn).toHaveBeenCalledTimes(1);

    // Recovery cleans up fallback banner and host.
    ready = true;
    await monitor.check();
    expect(document.getElementById('storage-warning-banner')).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
    monitor.destroy();
  });

  it('mounts and cleans up the inline fallback auth-expired banner without the lazy chunk', () => {
    const onReload = vi.fn();
    const banner = showAuthExpiredBannerFallback({ document, onReload });
    expect(banner.id).toBe(AUTH_EXPIRED_BANNER_ID);
    expect(banner.parentElement?.id).toBe(CONNECTIVITY_HOST_ID);

    const buttons = banner.querySelectorAll('button');
    expect(buttons.length).toBe(2);
    buttons[0].click();
    expect(onReload).toHaveBeenCalledTimes(1);

    buttons[1].click();
    expect(document.getElementById(AUTH_EXPIRED_BANNER_ID)).toBeNull();
    expect(document.getElementById(CONNECTIVITY_HOST_ID)).toBeNull();
  });
});
