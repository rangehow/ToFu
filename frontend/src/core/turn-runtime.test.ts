// @vitest-environment jsdom
/** Bounded LRU eviction and lifecycle contracts for TurnRuntime. */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  createConversationTurnRuntime,
  MAX_IDLE_HYDRATED_CONVERSATIONS,
  type RuntimeConversation,
} from './turn-runtime';
import type {
  ConversationSyncApi,
  ConversationSyncSnapshot,
  TurnRecord,
} from '../api/conversation-sync.generated';

class Source extends EventTarget {
  readyState = 1;
  closed = false;
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  close() {
    this.closed = true;
    this.readyState = 2;
  }
}

function makeTurn(
  conversationId: string,
  status: TurnRecord['status'] = 'completed',
): TurnRecord {
  return {
    turnId: `${conversationId}-turn-1`,
    presentationId: `${conversationId}-turn-1`,
    conversationId,
    laneId: 'main',
    ordinal: 1,
    actor: 'assistant',
    kind: 'reply',
    runId: '',
    status,
    currentAttemptId: `${conversationId}-attempt-1`,
    projection: { content: `reply for ${conversationId}` },
    projectionRevision: 1,
    settlement: {},
    createdAt: 1,
    updatedAt: 1,
  };
}

function makeSnapshot(
  conversationId: string,
  status: TurnRecord['status'] = 'completed',
): ConversationSyncSnapshot {
  return {
    ok: true,
    contract: 'tofu.conversation-sync.snapshot/v1',
    scope: { kind: 'conversation', ownerId: 7, threadId: conversationId },
    conversationId,
    conversationRevision: 1,
    syncSeq: 1,
    cursor: `cursor-${conversationId}`,
    serverBootId: 'boot',
    heartbeatIntervalMs: 15000,
    settings: {},
    turns: [makeTurn(conversationId, status)],
    attempts: [],
    queueItems: [],
  };
}

const cleanups: Array<() => void> = [];

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  cleanups.splice(0).forEach(dispose => dispose());
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('bounded idle conversation LRU eviction', () => {
  it('exports default MAX_IDLE_HYDRATED_CONVERSATIONS = 10', () => {
    expect(MAX_IDLE_HYDRATED_CONVERSATIONS).toBe(10);
  });

  it('evicts the oldest idle stores/coordinators beyond maxIdleConversations while preserving active and running ones', async () => {
    const conversations = new Map<string, RuntimeConversation>();
    const sourcesByConv = new Map<string, Source[]>();
    const turnStatusByConv = new Map<string, TurnRecord['status']>();
    const disposedIds: string[] = [];
    let activeId = '';

    const api = {
      snapshot: vi.fn(async (id: string) => makeSnapshot(id, turnStatusByConv.get(id) ?? 'completed')),
    };

    const runtime = createConversationTurnRuntime({
      api: api as unknown as ConversationSyncApi,
      maxIdleConversations: 3,
      findConversation: id => conversations.get(id) ?? null,
      isActive: conv => conv.id === activeId,
      renderState: () => true,
      disposeRenderedState: id => { disposedIds.push(id); },
      eventSourceFactory: request => {
        const source = new Source();
        const list = sourcesByConv.get(request.conversationId) ?? [];
        list.push(source);
        sourcesByConv.set(request.conversationId, list);
        return source as unknown as EventSource;
      },
    });
    cleanups.push(() => {
      for (const id of conversations.keys()) runtime.disposeConversation(id);
    });

    const getConv = (id: string): RuntimeConversation => {
      let conv = conversations.get(id);
      if (!conv) {
        conv = { id, title: id };
        conversations.set(id, conv);
      }
      return conv;
    };

    const switchTo = async (nextId: string) => {
      const prevId = activeId;
      activeId = nextId;
      const conv = getConv(nextId);
      if (!runtime.readRuntimeState(nextId)) {
        await runtime.hydrateConversation(conv);
      }
      runtime.reconcileConversationActivity(prevId || null, nextId);
    };

    // conv-2 has a running turn and must NEVER be evicted even when it is old and inactive.
    turnStatusByConv.set('conv-2', 'running');

    await switchTo('conv-1');
    await switchTo('conv-2');
    await switchTo('conv-3');
    await switchTo('conv-4');
    await switchTo('conv-5');

    // Idle conversations at this point: conv-1, conv-3, conv-4 (3 idle <= cap 3).
    // conv-2 is running (protected); conv-5 is active (protected).
    expect(disposedIds).toEqual([]);
    expect(runtime.readRuntimeState('conv-1')).not.toBeNull();
    expect(runtime.readRuntimeState('conv-2')).not.toBeNull();

    // Switching to conv-6 makes conv-5 idle too -> 4 idle (conv-1, conv-3, conv-4, conv-5) > cap 3.
    // Oldest idle (conv-1) MUST be evicted; running conv-2 and active conv-6 MUST survive.
    await switchTo('conv-6');
    expect(disposedIds).toEqual(['conv-1']);
    expect(runtime.readRuntimeState('conv-1')).toBeNull();
    expect(getConv('conv-1')._turnSnapshotRequired).toBe(true);
    expect(sourcesByConv.get('conv-1')?.every(s => s.closed)).toBe(true);
    expect(runtime.readRuntimeState('conv-2')).not.toBeNull();
    expect(runtime.hasLiveConnection('conv-2')).toBe(true);
    expect(runtime.readRuntimeState('conv-6')).not.toBeNull();

    // Touch conv-3 by revisiting it so conv-4 becomes the oldest idle conversation.
    await switchTo('conv-3');
    expect(disposedIds).toEqual(['conv-1']);

    // Switching to conv-7 overflows idle count again: conv-4 (LRU) is evicted, NOT conv-3 or running conv-2.
    await switchTo('conv-7');
    expect(disposedIds).toEqual(['conv-1', 'conv-4']);
    expect(runtime.readRuntimeState('conv-4')).toBeNull();
    expect(runtime.readRuntimeState('conv-3')).not.toBeNull();
    expect(runtime.readRuntimeState('conv-2')).not.toBeNull();
    expect(runtime.readRuntimeState('conv-7')).not.toBeNull();

    // Revisiting evicted conv-1 cleanly rehydrates a fresh store.
    const snapshotsBeforeRevisit = api.snapshot.mock.calls.length;
    await switchTo('conv-1');
    expect(api.snapshot.mock.calls.length).toBe(snapshotsBeforeRevisit + 1);
    expect(runtime.readRuntimeState('conv-1')).not.toBeNull();
    expect(getConv('conv-1')._turnSnapshotRequired).toBe(false);
  });

  it('never evicts conversations with pending optimistic commands or active turns even when cap is 0', async () => {
    const conversations = new Map<string, RuntimeConversation>();
    const disposedIds: string[] = [];
    let activeId = '';

    const api = {
      snapshot: vi.fn(async (id: string) => makeSnapshot(id, 'completed')),
    };

    const runtime = createConversationTurnRuntime({
      api: api as unknown as ConversationSyncApi,
      maxIdleConversations: 0,
      findConversation: id => conversations.get(id) ?? null,
      isActive: conv => conv.id === activeId,
      renderState: () => true,
      disposeRenderedState: id => { disposedIds.push(id); },
      eventSourceFactory: () => new Source() as unknown as EventSource,
    });
    cleanups.push(() => {
      for (const id of conversations.keys()) runtime.disposeConversation(id);
    });

    const convA: RuntimeConversation = { id: 'conv-a', title: 'A' };
    const convB: RuntimeConversation = { id: 'conv-b', title: 'B' };
    const convC: RuntimeConversation = { id: 'conv-c', title: 'C' };
    conversations.set('conv-a', convA);
    conversations.set('conv-b', convB);
    conversations.set('conv-c', convC);

    activeId = 'conv-a';
    await runtime.hydrateConversation(convA);
    runtime.markCommandPending(convA, 'conv-a-turn-1', 'regenerate');

    activeId = 'conv-b';
    await runtime.hydrateConversation(convB);
    runtime.reconcileConversationActivity('conv-a', 'conv-b');

    // conv-a has a pending optimistic command so it must NOT be evicted.
    expect(disposedIds).toEqual([]);
    expect(runtime.readRuntimeState('conv-a')).not.toBeNull();

    // Switch to conv-c: conv-b is fully idle -> evicted immediately (cap 0), conv-a & active conv-c retained.
    activeId = 'conv-c';
    await runtime.hydrateConversation(convC);
    runtime.reconcileConversationActivity('conv-b', 'conv-c');

    expect(disposedIds).toEqual(['conv-b']);
    expect(runtime.readRuntimeState('conv-b')).toBeNull();
    expect(runtime.readRuntimeState('conv-a')).not.toBeNull();
    expect(runtime.readRuntimeState('conv-c')).not.toBeNull();
  });
});
