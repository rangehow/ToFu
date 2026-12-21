// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createAttentionStore } from './attention-store';
import type { AttentionActRequest, AttentionSnapshot } from '../api/endpoint-registry/attention';

function sampleSnapshot(overrides?: Partial<AttentionSnapshot>): AttentionSnapshot {
  return {
    generatedAt: 1_797_824_400_000,
    items: [
      {
        id: 'att:board_action:coord-1:task-1',
        tier: 'owner_action',
        kind: 'board_owner_action',
        blocking: false,
        headline: '修复 P0 成本分支落地',
        whatToDo: '提交或移走主工作区重叠改动',
        context: 'canonical checkout 重叠 26 个路径',
        checkCondition: 'git status --porcelain overlap == 0',
        createdAt: 1_797_824_300_000,
        source: {
          scope: 'project',
          scopeLabel: 'ToFu',
          conversationId: 'coord-1',
          projectPath: '/repo/ToFu',
          taskKey: 'task-1',
          taskTitle: '修复 P0 成本分支落地',
        },
        actions: ['recheck', 'reply', 'open_conversation'],
      },
      {
        id: 'att:question:coord-1:hg_1',
        tier: 'decision',
        kind: 'request_user_decision',
        blocking: false,
        headline: '选择落地方式',
        question: '选择落地方式',
        responseType: 'choice',
        options: [{ id: '1', label: 'A' }, { id: '2', label: 'B' }],
        recommendation: 'A',
        createdAt: 1_797_824_200_000,
        source: {
          scope: 'project',
          scopeLabel: 'ToFu',
          conversationId: 'coord-1',
          projectPath: '/repo/ToFu',
          guidanceId: 'hg_1',
          taskKey: 'task-2',
        },
        actions: ['answer', 'confirm_default', 'open_conversation'],
      },
    ],
    counts: {
      blockingGate: 0,
      decision: 1,
      ownerAction: 1,
      exception: 0,
      deliverable: 0,
      actionRequired: 2,
      updates: 0,
      total: 2,
    },
    ...overrides,
  };
}

describe('createAttentionStore', () => {
  it('loads snapshot on connect, reacts to attention.changed push frames without polling, and coalesces concurrent refreshes', async () => {
    const hooks: {
      push: ((frame: unknown) => void) | null;
      reconnect: (() => void) | null;
    } = { push: null, reconnect: null };
    let resolveFirst: ((value: AttentionSnapshot) => void) | null = null;
    const read = vi.fn<() => Promise<AttentionSnapshot>>()
      .mockImplementationOnce(() => new Promise((resolve) => { resolveFirst = resolve; }))
      .mockImplementation(async () => sampleSnapshot({ generatedAt: 2 }));

    const store = createAttentionStore({
      read,
      act: vi.fn(async () => ({ ok: true })),
      resolvePush: () => ({
        subscribe: (_ch, _task, handler) => {
          hooks.push = handler;
          return () => { hooks.push = null; };
        },
        onReconnect: (listener) => {
          hooks.reconnect = listener;
          return () => { hooks.reconnect = null; };
        },
      }),
      wakeCoordinator: null,
    });

    const states: string[] = [];
    store.subscribe((s) => states.push(`${s.status}:${s.counts.actionRequired}`));
    store.connect();
    expect(store.getState().status).toBe('loading');

    // Push frame arrives while first read is in flight -> coalesces to one trailing refresh
    hooks.push?.({ type: 'attention.changed', reason: 'board' });
    hooks.push?.({ type: 'attention.changed', reason: 'report' });
    resolveFirst!(sampleSnapshot({ generatedAt: 1 }));
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));

    expect(store.getState().status).toBe('ready');
    expect(store.getState().counts.actionRequired).toBe(2);
    expect(store.itemForTask('coord-1', 'task-1')?.id).toBe('att:board_action:coord-1:task-1');
    expect(store.itemByGuidanceId('hg_1')?.id).toBe('att:question:coord-1:hg_1');
    expect(store.itemsForProject('/repo/ToFu/').length).toBe(2);

    // Reconnect triggers a refresh
    hooks.reconnect?.();
    await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(3));

    store.dispose();
    expect(hooks.push).toBeNull();
  });

  it('tracks busyItemIds during act() and refreshes snapshot after completion', async () => {
    let resolveAct: ((v: Record<string, unknown>) => void) | null = null;
    const read = vi.fn(async () => sampleSnapshot());
    const act = vi.fn(() => new Promise<Record<string, unknown>>((resolve) => { resolveAct = resolve; }));

    const store = createAttentionStore({
      read,
      act,
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    await store.refresh(true);
    expect(read).toHaveBeenCalledTimes(1);

    const pending = store.act('att:board_action:coord-1:task-1', {
      kind: 'board_owner_action',
      action: 'recheck',
      projectPath: '/repo/ToFu',
      taskKey: 'task-1',
    });
    expect(store.getState().busyItemIds.has('att:board_action:coord-1:task-1')).toBe(true);

    resolveAct!({ disposition: 'woken' });
    await pending;
    expect(store.getState().busyItemIds.has('att:board_action:coord-1:task-1')).toBe(false);
    expect(read).toHaveBeenCalledTimes(2);
    store.dispose();
  });

  it('normalizes operations snapshot safely and defaults to empty arrays when omitted by older backends', async () => {
    const legacyStore = createAttentionStore({
      read: vi.fn(async () => sampleSnapshot()),
      act: vi.fn(async () => ({ ok: true })),
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    await legacyStore.refresh(true);
    expect(legacyStore.getState().operations).toEqual({
      leads: [],
      workerFailures: [],
      queueBacklogs: [],
    });
    legacyStore.dispose();

    const richStore = createAttentionStore({
      read: vi.fn(async () => sampleSnapshot({
        operations: {
          leads: [{
            conversationId: 'coord-1',
            role: 'project_coordinator',
            title: 'ToFu Lead',
            projectPath: '/repo/ToFu',
            phase: 'queue_jammed',
            phaseReason: '150 watch events queued behind a human gate',
            queueDepth: 152,
            inboxUnreadCount: 4,
            queueBreakdown: [{ kind: 'watch', count: 150 }, { kind: 'human', count: 2 }],
            activeWorkers: 2,
            failedWorkers: 3,
            openQuestions: 1,
            dirtyCheckout: true,
            integrationAhead: 5,
            availableActions: ['clear_pending_queue', 'revive_lead', 'sync_integration_branch'],
          }],
          workerFailures: [{
            assignmentId: 'asgn-fail-1',
            workerConversationId: 'worker-fail-1',
            coordinatorConversationId: 'coord-1',
            projectPath: '/repo/ToFu',
            title: '[FIX-1] Storage test',
            status: 'failed',
            errorClass: 'quota_exhausted',
            errorSummary: '429 rate limit exceeded on provider',
            updatedAtMs: 1_797_824_350_000,
          }],
          queueBacklogs: [{
            conversationId: 'coord-1',
            title: 'ToFu Lead',
            role: 'project_coordinator',
            queueDepth: 152,
            inboxUnreadCount: 4,
            headStatus: 'blocked_gate',
            breakdown: [{ kind: 'watch', count: 150 }, { kind: 'human', count: 2 }],
          }],
        },
      })),
      act: vi.fn(async () => ({ ok: true })),
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    await richStore.refresh(true);
    expect(richStore.getState().operations.leads).toHaveLength(1);
    expect(richStore.getState().operations.leads[0]).toMatchObject({
      conversationId: 'coord-1',
      phase: 'queue_jammed',
      queueDepth: 152,
      failedWorkers: 3,
      dirtyCheckout: true,
      integrationAhead: 5,
    });
    expect(richStore.getState().operations.workerFailures[0]).toMatchObject({
      assignmentId: 'asgn-fail-1',
      errorClass: 'quota_exhausted',
    });
    expect(richStore.getState().operations.queueBacklogs[0]).toMatchObject({
      conversationId: 'coord-1',
      headStatus: 'blocked_gate',
      queueDepth: 152,
    });
    richStore.dispose();
  });

  it('dispatches all 8 operational POST /api/v4/attention/act helpers with exact wire payloads and refreshes', async () => {
    const read = vi.fn(async () => sampleSnapshot());
    const act = vi.fn<(payload: AttentionActRequest) => Promise<Record<string, unknown>>>(async () => ({ ok: true }));
    const store = createAttentionStore({
      read,
      act,
      resolvePush: () => null,
      wakeCoordinator: null,
    });

    await store.clearPendingQueue('coord-1');
    await store.dismissQuestion('hg_1', { conversationId: 'coord-1', reason: 'stale' });
    await store.bulkConfirmDefault({ questionIds: ['hg_1', 'hg_2'], conversationId: 'coord-1' });
    await store.bulkDismissQuestions({ questionIds: ['hg_3'], reason: 'duplicate' });
    await store.retryFailedWorker('asgn-1', '/repo/ToFu', 'coord-1');
    await store.archiveFailedWorker('asgn-2', '/repo/ToFu', 'coord-1');
    await store.reviveLead('/repo/ToFu', 'coord-1', 'owner_nudge');
    await store.syncIntegrationBranch('/repo/ToFu');

    expect(act.mock.calls.map(([payload]) => payload)).toEqual([
      { action: 'clear_pending_queue', conversationId: 'coord-1' },
      { action: 'dismiss_question', questionId: 'hg_1', conversationId: 'coord-1', reason: 'stale' },
      { action: 'bulk_confirm_default', questionIds: ['hg_1', 'hg_2'], conversationId: 'coord-1' },
      { action: 'bulk_dismiss_questions', questionIds: ['hg_3'], reason: 'duplicate' },
      { action: 'retry_failed_worker', assignmentId: 'asgn-1', projectPath: '/repo/ToFu', coordinatorConversationId: 'coord-1' },
      { action: 'archive_failed_worker', assignmentId: 'asgn-2', projectPath: '/repo/ToFu', coordinatorConversationId: 'coord-1' },
      { action: 'revive_lead', projectPath: '/repo/ToFu', conversationId: 'coord-1', reason: 'owner_nudge' },
      { action: 'sync_integration_branch', projectPath: '/repo/ToFu' },
    ]);
    expect(read).toHaveBeenCalledTimes(8);
    store.dispose();
  });
});
