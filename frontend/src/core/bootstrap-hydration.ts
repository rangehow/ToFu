/**
 * Single-flight first-screen workspace bootstrap hydration.
 *
 * Responsibility: collapse the cold-boot HTTP waterfall (`users/me`,
 * `users/me/ui-language`, `server-config`, `model-routing`, `folders`,
 * `conversations?meta=1`, `conversations/pending-resume`) into one concurrent
 * `GET /api/v4/bootstrap` round-trip. Each section is consumed at most once
 * during cold boot; every subsequent refresh, mutation reload, or error
 * transparently falls back to its dedicated endpoint.
 *
 * Isolation: when `startWorkspaceBootstrap` has not been invoked (such as in
 * unit tests), every consumer immediately returns `undefined` with zero side
 * effects.
 */

export interface WorkspaceBootstrapConversationHeaders {
  etag?: string | null;
  totalCount?: string | null;
}

export interface WorkspaceBootstrapPayload {
  ready?: { ok?: boolean; storageReady?: boolean; status?: number };
  authMode?: Record<string, unknown> | null;
  identity?: Record<string, unknown> | null;
  uiLanguage?: { ownerId: number; language: string | null; revision: number } | null;
  serverConfig?: Record<string, unknown> | null;
  modelRouting?: Record<string, unknown> | null;
  folders?: { items?: unknown[]; [key: string]: unknown } | null;
  conversations?: { items?: unknown[]; [key: string]: unknown } | null;
  conversationsHeaders?: WorkspaceBootstrapConversationHeaders | null;
  pendingResume?: Record<string, unknown> | null;
}

export type BootstrapSectionKey =
  | 'identity'
  | 'uiLanguage'
  | 'serverConfig'
  | 'modelRouting'
  | 'folders'
  | 'conversations'
  | 'pendingResume';

export interface StartWorkspaceBootstrapOptions {
  exclude?: readonly BootstrapSectionKey[];
}

interface BootstrapState {
  inflight: Promise<WorkspaceBootstrapPayload | null>;
  settled: boolean;
  consumed: Set<BootstrapSectionKey>;
  excluded: Set<BootstrapSectionKey>;
  pendingReads: Map<BootstrapSectionKey, Promise<unknown>>;
}

let activeBootstrap: BootstrapState | null = null;

function awaitWithSignal<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) {
    return Promise.reject(signal.reason ?? new DOMException('Aborted', 'AbortError'));
  }
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => {
      signal.removeEventListener('abort', onAbort);
      reject(signal.reason ?? new DOMException('Aborted', 'AbortError'));
    };
    signal.addEventListener('abort', onAbort, { once: true });
    void promise.then(
      (value) => {
        signal.removeEventListener('abort', onAbort);
        resolve(value);
      },
      (error: unknown) => {
        signal.removeEventListener('abort', onAbort);
        reject(error);
      },
    );
  });
}

/** Start the single-flight bootstrap request once per page load. */
export function startWorkspaceBootstrap(
  loader: () => Promise<WorkspaceBootstrapPayload | null>,
  options?: StartWorkspaceBootstrapOptions,
): Promise<WorkspaceBootstrapPayload | null> {
  if (activeBootstrap) return activeBootstrap.inflight;
  const state: BootstrapState = {
    inflight: Promise.resolve(null),
    settled: false,
    consumed: new Set<BootstrapSectionKey>(),
    excluded: new Set<BootstrapSectionKey>(options?.exclude ?? []),
    pendingReads: new Map<BootstrapSectionKey, Promise<unknown>>(),
  };
  let rawPromise: Promise<WorkspaceBootstrapPayload | null>;
  try {
    rawPromise = Promise.resolve(loader());
  } catch {
    rawPromise = Promise.resolve(null);
  }
  state.inflight = rawPromise
    .catch(() => null)
    .then((payload) => {
      state.settled = true;
      state.pendingReads.clear();
      return payload && typeof payload === 'object' ? payload : null;
    });
  activeBootstrap = state;
  return state.inflight;
}

/**
 * Consume one bootstrap section at most once during initial cold boot.
 * Concurrent cold-boot callers requesting the same section while bootstrap is
 * still in-flight share the single resolution; any call after settlement
 * returns `undefined` so refreshes always hit the live dedicated endpoint.
 */
export function consumeBootstrapSection<K extends BootstrapSectionKey>(
  key: K,
  signal?: AbortSignal,
): Promise<NonNullable<WorkspaceBootstrapPayload[K]> | undefined> {
  const state = activeBootstrap;
  if (!state) return Promise.resolve(undefined);
  if (state.excluded.has(key)) return Promise.resolve(undefined);

  const sharedPending = !state.settled ? state.pendingReads.get(key) : undefined;
  if (sharedPending) {
    return awaitWithSignal(
      sharedPending as Promise<NonNullable<WorkspaceBootstrapPayload[K]> | undefined>,
      signal,
    );
  }
  if (state.consumed.has(key)) return Promise.resolve(undefined);

  state.consumed.add(key);
  const read = state.inflight.then((payload) => {
    const value = payload?.[key];
    return value === null || value === undefined
      ? undefined
      : (value as NonNullable<WorkspaceBootstrapPayload[K]>);
  });
  if (!state.settled) {
    state.pendingReads.set(key, read);
  }
  return awaitWithSignal(read, signal);
}

/** Consume the initial conversation metadata catalog together with its response headers. */
export function consumeBootstrapConversations(signal?: AbortSignal): Promise<{
  data: NonNullable<WorkspaceBootstrapPayload['conversations']>;
  headers: WorkspaceBootstrapConversationHeaders | null;
} | undefined> {
  const state = activeBootstrap;
  if (!state) return Promise.resolve(undefined);
  if (state.excluded.has('conversations') || state.consumed.has('conversations')) {
    return Promise.resolve(undefined);
  }

  state.consumed.add('conversations');
  const read = state.inflight.then((payload) => {
    const data = payload?.conversations;
    if (!data || !Array.isArray(data.items)) return undefined;
    return {
      data,
      headers: payload?.conversationsHeaders ?? null,
    };
  });
  return awaitWithSignal(read, signal);
}

/** Reset module state for deterministic unit testing. */
export function resetWorkspaceBootstrapForTests(): void {
  activeBootstrap = null;
}
