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
});
