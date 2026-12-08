import { describe, expect, it, vi } from 'vitest';
import { createAvailabilityHealthProbeCoordinator } from './availability-health-probe';

function manualSchedule() {
  let next = 0;
  const timers = new Map<number, () => void>();
  return {
    setTimeout: (callback: () => void) => {
      next += 1;
      timers.set(next, callback);
      return next;
    },
    clearTimeout: (handle: number) => { timers.delete(handle); },
    fireAll: () => {
      for (const [handle, callback] of [...timers]) {
        timers.delete(handle);
        callback();
      }
    },
    size: () => timers.size,
  };
}

const response = { ok: true, status: 200 };

describe('availability health probe coordinator', () => {
  it('releases a wire promise that never settles so the next poll is fresh', async () => {
    const schedule = manualSchedule();
    const request = vi.fn(() => new Promise<never>(() => {}));
    const owner = createAvailabilityHealthProbeCoordinator({ request, schedule });

    const first = owner.probe(4_000);
    schedule.fireAll();
    await expect(first).resolves.toBeNull();
    expect(schedule.size()).toBe(0);

    const second = owner.probe(4_000);
    schedule.fireAll();
    await expect(second).resolves.toBeNull();
    expect(request).toHaveBeenCalledTimes(2);
  });

  it('shares one in-flight request and clears its deadline on success', async () => {
    const schedule = manualSchedule();
    let settle!: (value: typeof response) => void;
    const request = vi.fn(() => new Promise<typeof response>(resolve => { settle = resolve; }));
    const owner = createAvailabilityHealthProbeCoordinator({ request, schedule });

    const first = owner.probe(4_000);
    const second = owner.probe(4_000);
    await Promise.resolve();
    expect(request).toHaveBeenCalledTimes(1);
    expect(first).toBe(second);

    settle(response);
    await expect(first).resolves.toEqual(response);
    expect(schedule.size()).toBe(0);
  });

  it('does not let a late wire result replace a released flight', async () => {
    const schedule = manualSchedule();
    let settle!: (value: typeof response) => void;
    const request = vi.fn(() => new Promise<typeof response>(resolve => { settle = resolve; }));
    const owner = createAvailabilityHealthProbeCoordinator({ request, schedule });

    const timedOut = owner.probe(4_000);
    schedule.fireAll();
    await expect(timedOut).resolves.toBeNull();

    const fresh = owner.probe(4_000);
    await Promise.resolve();
    settle(response);
    await expect(fresh).resolves.toEqual(response);
    expect(request).toHaveBeenCalledTimes(2);
  });
});
