import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  consumeBootstrapConversations,
  consumeBootstrapSection,
  resetWorkspaceBootstrapForTests,
  startWorkspaceBootstrap,
  type WorkspaceBootstrapPayload,
} from './bootstrap-hydration';

describe('bootstrap-hydration', () => {
  afterEach(() => {
    resetWorkspaceBootstrapForTests();
  });

  it('returns undefined when bootstrap was never started (unit-test isolation)', async () => {
    expect(await consumeBootstrapSection('identity')).toBeUndefined();
    expect(await consumeBootstrapConversations()).toBeUndefined();
  });

  it('deduplicates in-flight boot reads, consumes once, and falls back on subsequent refreshes', async () => {
    let resolveBootstrap!: (val: WorkspaceBootstrapPayload | null) => void;
    const loader = vi.fn(
      () =>
        new Promise<WorkspaceBootstrapPayload | null>((resolve) => {
          resolveBootstrap = resolve;
        }),
    );

    const p1 = startWorkspaceBootstrap(loader);
    const p2 = startWorkspaceBootstrap(loader);
    expect(p1).toBe(p2);
    expect(loader).toHaveBeenCalledTimes(1);

    // Concurrent boot callers share the single in-flight identity resolution
    const idReadA = consumeBootstrapSection('identity');
    const idReadB = consumeBootstrapSection('identity');
    const convRead = consumeBootstrapConversations();
    const missingRead = consumeBootstrapSection('pendingResume');

    resolveBootstrap({
      identity: { ownerId: 1, name: 'owner' },
      conversations: { items: [{ id: 'c1', title: 'Hello' }] },
      conversationsHeaders: { etag: '"abc"', totalCount: '1' },
      pendingResume: null,
    });

    expect(await idReadA).toEqual({ ownerId: 1, name: 'owner' });
    expect(await idReadB).toEqual({ ownerId: 1, name: 'owner' });
    expect(await convRead).toEqual({
      data: { items: [{ id: 'c1', title: 'Hello' }] },
      headers: { etag: '"abc"', totalCount: '1' },
    });
    expect(await missingRead).toBeUndefined();

    // Subsequent calls after settlement hit the live dedicated endpoints
    expect(await consumeBootstrapSection('identity')).toBeUndefined();
    expect(await consumeBootstrapConversations()).toBeUndefined();
  });

  it('falls back transparently when bootstrap loader throws or rejects', async () => {
    startWorkspaceBootstrap(async () => {
      throw new Error('offline');
    });
    expect(await consumeBootstrapSection('serverConfig')).toBeUndefined();
    expect(await consumeBootstrapSection('folders')).toBeUndefined();
  });

  it('resolves excluded sections immediately to undefined without waiting for in-flight bootstrap', async () => {
    let resolveBootstrap!: (val: WorkspaceBootstrapPayload | null) => void;
    startWorkspaceBootstrap(
      () =>
        new Promise<WorkspaceBootstrapPayload | null>((resolve) => {
          resolveBootstrap = resolve;
        }),
      { exclude: ['modelRouting'] },
    );

    // Must settle immediately to undefined while bootstrap is still pending.
    const excluded = await Promise.race([
      consumeBootstrapSection('modelRouting'),
      Promise.resolve().then(() => 'still-pending' as const),
    ]);
    expect(excluded).toBeUndefined();

    // Non-excluded sections still hydrate normally from the same in-flight bootstrap.
    const configRead = consumeBootstrapSection('serverConfig');
    resolveBootstrap({ serverConfig: { version: 1 }, modelRouting: null });
    expect(await configRead).toEqual({ version: 1 });

    // Subsequent reads of excluded sections after settlement remain undefined.
    expect(await consumeBootstrapSection('modelRouting')).toBeUndefined();
  });

  it('does not burn the conversations section when an early waiter aborts before bootstrap settles', async () => {
    let resolveBootstrap!: (val: WorkspaceBootstrapPayload | null) => void;
    startWorkspaceBootstrap(
      () =>
        new Promise<WorkspaceBootstrapPayload | null>((resolve) => {
          resolveBootstrap = resolve;
        }),
    );

    const earlyAbort = new AbortController();
    const firstWait = consumeBootstrapConversations(earlyAbort.signal);
    earlyAbort.abort(new DOMException('timed out', 'TimeoutError'));
    await expect(firstWait).rejects.toThrow();

    // A second waiter joining before settlement must still receive the shared payload.
    const secondWait = consumeBootstrapConversations();
    resolveBootstrap({
      conversations: { items: [{ id: 'c1', title: 'Survived' }] },
      conversationsHeaders: { etag: '"e1"', totalCount: '1' },
    });
    expect(await secondWait).toEqual({
      data: { items: [{ id: 'c1', title: 'Survived' }] },
      headers: { etag: '"e1"', totalCount: '1' },
    });
    // Now that a waiter actually received it, subsequent calls fall back to dedicated endpoint.
    expect(await consumeBootstrapConversations()).toBeUndefined();
  });
});
