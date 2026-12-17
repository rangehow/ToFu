import { describe, expect, it, vi } from 'vitest';
import { createModelPickerStartup } from './model-picker-startup';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

function setup(initial: { active?: boolean; routingActive?: boolean } = {}) {
  const config: Array<ReturnType<typeof deferred<string>>> = [];
  const routing: Array<ReturnType<typeof deferred<{ revision: number }>>> = [];
  const applied: Array<['config', string] | ['routing', { revision: number }]> = [];
  const failures: unknown[] = [];
  let active = initial.active ?? true;
  let routingActive = initial.routingActive ?? true;
  let onBootReady: (() => void) | null = null;
  let onActivity: (() => void) | null = null;
  let onRoutingActivity: (() => void) | null = null;
  let disposed = 0;
  const timers = new Map<number, () => void>();
  let nextTimer = 0;

  const picker = createModelPickerStartup<string, { revision: number }>({
    loadConfig: () => {
      const next = deferred<string>();
      config.push(next);
      return next.promise;
    },
    loadRouting: () => {
      const next = deferred<{ revision: number }>();
      routing.push(next);
      return next.promise;
    },
    applyConfig: (value) => applied.push(['config', value]),
    applyRouting: (value) => applied.push(['routing', value]),
    routingRevision: (value) => value.revision,
    showFailure: (error) => failures.push(error),
    onBootReady: (cb) => {
      onBootReady = cb;
      return () => { disposed += 1; };
    },
    isActive: () => active,
    onActivityChange: (cb) => {
      onActivity = cb;
      return () => { disposed += 1; };
    },
    isRoutingActive: () => routingActive,
    onRoutingActivityChange: (cb) => {
      onRoutingActivity = cb;
      return () => { disposed += 1; };
    },
    scheduleRetry: (cb) => {
      const id = ++nextTimer;
      timers.set(id, cb);
      return id;
    },
    cancelRetry: (handle) => {
      timers.delete(handle as number);
    },
  });

  return {
    picker,
    config,
    routing,
    applied,
    failures,
    timers,
    setActive(next: boolean) {
      active = next;
      onActivity?.();
    },
    setRoutingActive(next: boolean) {
      routingActive = next;
      onRoutingActivity?.();
    },
    bootReady() {
      onBootReady?.();
    },
    fireRetry() {
      const entry = timers.entries().next().value as [number, () => void] | undefined;
      if (!entry) throw new Error('no scheduled retry');
      timers.delete(entry[0]);
      entry[1]();
    },
    disposedCount: () => disposed,
  };
}

describe('createModelPickerStartup routing deferral', () => {
  it('loads serverConfig while skipping loadRouting when world hides classic chrome, then loads routing once on activation without refetching config', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(0);

    s.config[0].resolve('flags-and-policy');
    await boot;
    expect(s.applied).toEqual([['config', 'flags-and-policy']]);
    expect(s.routing).toHaveLength(0);

    // Tab visibility changes while still on #/world must not trigger loadRouting.
    s.setActive(false);
    s.setActive(true);
    expect(s.routing).toHaveLength(0);

    // Leaving #/world triggers loadRouting exactly once without re-fetching config.
    s.setRoutingActive(true);
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(1);

    // Repeated activation events while in-flight are idempotent.
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(1);

    s.routing[0].resolve({ revision: 7 });
    await vi.waitFor(() => {
      expect(s.applied).toEqual([
        ['config', 'flags-and-policy'],
        ['routing', { revision: 7 }],
      ]);
    });

    // Repeated activation events after completion do not re-fetch routing.
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(1);

    s.picker.destroy();
    expect(s.disposedCount()).toBe(3);
  });

  it('wakes deferred routing immediately if activated while config read is still in flight', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(0);

    // User switches to #/chat before config settles.
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(0);

    s.config[0].resolve('policy');
    await boot;
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(1);

    s.routing[0].resolve({ revision: 2 });
    await vi.waitFor(() => {
      expect(s.applied).toEqual([
        ['config', 'policy'],
        ['routing', { revision: 2 }],
      ]);
    });
    s.picker.destroy();
  });

  it('ensureRouting forces a single routing load (e.g. opening model picker) and retries on transient failure', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.routing).toHaveLength(0);
    s.config[0].resolve('policy');
    await boot;

    const first = s.picker.ensureRouting();
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(1);
    // Calling ensureRouting again while in flight coalesces.
    expect(s.picker.ensureRouting()).toBe(first);

    s.routing[0].reject({ status: 503, code: 'backend_unavailable' });
    await first;
    expect(s.failures).toHaveLength(1);
    expect(s.timers.size).toBe(1);

    s.fireRetry();
    expect(s.config).toHaveLength(1);
    expect(s.routing).toHaveLength(2);
    s.routing[1].resolve({ revision: 9 });
    await vi.waitFor(() => {
      expect(s.applied.at(-1)).toEqual(['routing', { revision: 9 }]);
    });

    // Once loaded, ensureRouting is a no-op.
    await s.picker.ensureRouting();
    expect(s.routing).toHaveLength(2);
    s.picker.destroy();
  });

  it('adopting committed routing (e.g. opening Settings on #/world) satisfies the deferred load', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.routing).toHaveLength(0);
    s.config[0].resolve('policy');
    await boot;

    expect(s.picker.adoptRouting({ revision: 5 })).toBe(true);
    expect(s.applied).toEqual([
      ['config', 'policy'],
      ['routing', { revision: 5 }],
    ]);

    // Later leaving #/world must not fire a redundant loadRouting call.
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(0);
    s.picker.destroy();
  });

  it('cancels a deferred-routing retry when returning to #/world and retries cleanly when entering chat again', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.routing).toHaveLength(0);
    s.config[0].resolve('policy');
    await boot;

    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(1);
    s.routing[0].reject({ code: 'network' });
    await vi.waitFor(() => expect(s.timers.size).toBe(1));

    // Going back to #/world cancels the scheduled retry and does not poll on tab wake.
    s.setRoutingActive(false);
    expect(s.timers.size).toBe(0);
    s.setActive(false);
    s.setActive(true);
    expect(s.routing).toHaveLength(1);

    // Returning to #/chat retries routing once.
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(2);
    s.routing[1].resolve({ revision: 11 });
    await vi.waitFor(() => {
      expect(s.applied.at(-1)).toEqual(['routing', { revision: 11 }]);
    });
    s.picker.destroy();
  });

  it('waits until the tab becomes visible if routing activates while hidden, and keeps routing deferred on boot-ready while on #/world', async () => {
    const s = setup({ active: true, routingActive: false });
    const boot = s.picker.load();
    expect(s.routing).toHaveLength(0);
    s.config[0].resolve('policy-v1');
    await boot;

    // boot-ready while still on #/world refreshes config without loading routing.
    s.bootReady();
    expect(s.config).toHaveLength(2);
    expect(s.routing).toHaveLength(0);
    s.config[1].resolve('policy-v2');
    await vi.waitFor(() => expect(s.applied).toHaveLength(2));

    // Switching to #/chat while tab is hidden defers until tab becomes visible.
    s.setActive(false);
    s.setRoutingActive(true);
    expect(s.routing).toHaveLength(0);

    s.setActive(true);
    expect(s.routing).toHaveLength(1);
    s.routing[0].resolve({ revision: 12 });
    await vi.waitFor(() => expect(s.applied).toHaveLength(3));
    s.picker.destroy();
  });
});
