/**
 * Cold-boot request coalescing helpers shared by the application shell and
 * tested independently without triggering application top-level side effects.
 */

export interface BootstrapReadyPayload {
  ready?: {
    ok?: boolean;
    storageReady?: boolean;
    status?: number;
  } | null;
}

export interface CoalescedBootRequestOptions {
  readonly request: <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T>;
  readonly getBootstrapPromise: () => Promise<BootstrapReadyPayload | null> | undefined;
  readonly now?: () => number;
}

/**
 * Wrap the transport passed to `startBootSplash` so the very first
 * `GET /api/v4/boot` probe coalesces with the already in-flight
 * `GET /api/v4/bootstrap` request. When bootstrap reports both `ready.ok` and
 * `ready.storageReady`, synthesize an immediate ready BootSnapshot without
 * issuing a duplicate `/api/v4/boot` request. Any not-ready, timed-out, or
 * failed bootstrap falls straight through to `/api/v4/boot` for per-phase boot
 * diagnostics, and all retries or non-GET requests always go directly to the
 * underlying transport.
 */
export function createCoalescedBootRequest(
  opts: CoalescedBootRequestOptions,
): <T = unknown>(path: string, options?: Record<string, unknown>) => Promise<T> {
  const { request, getBootstrapPromise, now = () => Date.now() } = opts;
  let coalescedOnce = false;

  return async <T = unknown>(path: string, options?: Record<string, unknown>): Promise<T> => {
    if (!coalescedOnce && path === '/api/v4/boot' && !options?.method) {
      coalescedOnce = true;
      const bootstrapPromise = getBootstrapPromise();
      if (bootstrapPromise && typeof bootstrapPromise.then === 'function') {
        const timeoutMs = typeof options?.timeout === 'number' && options.timeout > 0
          ? options.timeout
          : undefined;
        let timer: ReturnType<typeof globalThis.setTimeout> | undefined;
        try {
          const settled = await (timeoutMs
            ? Promise.race([
                bootstrapPromise.catch(() => null),
                new Promise<null>((resolve) => {
                  timer = globalThis.setTimeout(() => resolve(null), timeoutMs);
                }),
              ])
            : bootstrapPromise.catch(() => null));
          if (settled?.ready?.ok === true && settled.ready.storageReady === true) {
            return {
              status: 'ready',
              phaseTotal: 0,
              phases: [],
              currentPhase: null,
              failedPhase: null,
              error: null,
              retryCount: 0,
              elapsedS: 0,
              readyAt: now(),
            } as T;
          }
        } finally {
          if (timer !== undefined) globalThis.clearTimeout(timer);
        }
      }
    }
    return request<T>(path, options);
  };
}
