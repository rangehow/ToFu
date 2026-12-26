// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { createAttentionStore } from '../../core/attention-store';
import type { AttentionSnapshot } from '../../api/endpoint-registry/attention';
import { mountAttentionCenter } from './index';

function buildFixtureSnapshot(): AttentionSnapshot {
  return {
    generatedAt: 1_797_824_400_000,
    items: [
      {
        id: 'att:question:coord-tofu:hg_1',
        tier: 'decision',
        kind: 'request_user_decision',
        blocking: false,
        headline: '选择落地方式',
        question: '选择落地方式',
        responseType: 'choice',
        options: [{ id: '1', label: '先提交主工作区' }, { id: '2', label: '移到新分支' }],
        recommendation: '先提交主工作区',
        defaultText: '先提交主工作区',
        createdAt: 1_797_824_100_000,
        source: {
          scope: 'project',
          scopeLabel: 'ToFu',
          conversationId: 'coord-tofu',
          projectPath: '/repo/ToFu',
          guidanceId: 'hg_1',
          taskKey: 'task-dec-1',
        },
        actions: ['answer', 'confirm_default', 'open_conversation'],
      },
      {
        id: 'att:board_action:coord-tofu:task-oa-1',
        tier: 'owner_action',
        kind: 'board_owner_action',
        blocking: false,
        headline: '修复 P0 成本分支落地',
        whatToDo: '提交或移走 canonical checkout 中的重叠改动',
        context: 'canonical checkout 重叠 26 个路径',
        checkCondition: 'git status --porcelain overlap == 0',
        createdAt: 1_797_824_200_000,
        source: {
          scope: 'project',
          scopeLabel: 'ToFu',
          conversationId: 'coord-tofu',
          projectPath: '/repo/ToFu',
          taskKey: 'task-oa-1',
          taskTitle: '修复 P0 成本分支落地',
        },
        actions: ['recheck', 'reply', 'open_conversation'],
      },
      {
        id: 'att:owner_record:rec-1',
        tier: 'deliverable',
        kind: 'owner_attention_record',
        blocking: false,
        headline: '已完成修复并等待交付确认',
        createdAt: 1_797_824_300_000,
        source: {
          scope: 'project',
          scopeLabel: 'ToFu',
          conversationId: 'coord-tofu',
          projectPath: '/repo/ToFu',
          recordId: 'rec-1',
        },
        actions: ['acknowledge', 'open_conversation'],
      },
    ],
    counts: {
      blockingGate: 0,
      decision: 1,
      ownerAction: 1,
      exception: 0,
      deliverable: 1,
      actionRequired: 2,
      updates: 1,
      total: 3,
    },
  };
}

describe('attention-center surface', () => {
  it('mounts with provenance, renders human-first owner_action with collapsible check, and triggers inline act calls', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const actSpy = vi.fn(async () => ({ ok: true }));
    const readSpy = vi.fn(async () => buildFixtureSnapshot());
    const openConvSpy = vi.fn();
    const locateSpy = vi.fn();
    const store = createAttentionStore({
      read: readSpy,
      act: actSpy,
      resolvePush: () => null,
      wakeCoordinator: null,
    });

    const ctrl = mountAttentionCenter(host, {
      store,
      variant: 'drawer',
      translate: (key) => key,
      now: () => 1_797_824_400_000,
      onOpenConversation: openConvSpy,
      onLocatePerson: locateSpy,
    });

    expect(host.dataset.surface).toBe('attention-center');
    expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/attention-center/index.ts');

    await vi.waitFor(() => {
      expect(host.querySelectorAll('.ac-card').length).toBe(2);
    });

    // Check owner_action card renders human-first callout + collapsed details
    const oaCard = host.querySelector<HTMLElement>('[data-attention-id="att:board_action:coord-tofu:task-oa-1"]')!;
    expect(oaCard.querySelector('.ac-callout--action')?.textContent).toContain('提交或移走 canonical checkout 中的重叠改动');
    const details = oaCard.querySelector<HTMLDetailsElement>('details.ac-details')!;
    expect(details.open).toBe(false);
    expect(details.querySelector('.ac-details-code')?.textContent).toContain('git status --porcelain');

    // Click "我已处理，立即复检"
    oaCard.querySelector<HTMLButtonElement>('[data-attention-action="recheck"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(oaCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenCalledWith({
      kind: 'board_owner_action',
      action: 'recheck',
      projectPath: '/repo/ToFu',
      taskKey: 'task-oa-1',
    });

    // Toggle inline reply box, type draft, and confirm draft survives store refresh!
    oaCard.querySelector<HTMLButtonElement>('[data-attention-action="toggle-reply"]')!.click();
    const textarea = oaCard.querySelector<HTMLTextAreaElement>('textarea.ac-textarea')!;
    textarea.value = '主工作区改动保留，不要覆盖';
    textarea.dispatchEvent(new Event('input'));
    await store.refresh(true);
    expect(oaCard.querySelector<HTMLTextAreaElement>('textarea.ac-textarea')!.value).toBe('主工作区改动保留，不要覆盖');

    // Click option button on decision card
    const decCard = host.querySelector<HTMLElement>('[data-attention-id="att:question:coord-tofu:hg_1"]')!;
    decCard.querySelector<HTMLButtonElement>('[data-attention-action="choose-option"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(2));
    expect(actSpy).toHaveBeenLastCalledWith({
      kind: 'request_user_decision',
      action: 'answer',
      conversationId: 'coord-tofu',
      guidanceId: 'hg_1',
      response: '先提交主工作区',
    });

    // Focus switches tab to 'updates' for deliverable record
    ctrl.focus({ itemId: 'att:owner_record:rec-1' });
    const recCard = host.querySelector<HTMLElement>('[data-attention-id="att:owner_record:rec-1"]')!;
    expect(recCard.dataset.focused).toBe('true');

    // Click locate person and open conversation
    recCard.querySelector<HTMLButtonElement>('[data-attention-action="open-conversation"]')!.click();
    recCard.querySelector<HTMLButtonElement>('[data-attention-action="locate-person"]')!.click();
    expect(openConvSpy).toHaveBeenCalledTimes(1);
    expect(locateSpy).toHaveBeenCalledWith('coord-tofu');

    ctrl.dispose();
    store.dispose();
    host.remove();
    expect(host.dataset.surface).toBeUndefined();
  });

  it('renders Decision Triage Bulk Bar and Operations tabs (Leads, Worker Failure Radar, Queue Backlogs) with 1-click interventions', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const actSpy = vi.fn(async () => ({ ok: true }));
    const openConvSpy = vi.fn();
    const base = buildFixtureSnapshot();
    const richSnapshot: AttentionSnapshot = {
      ...base,
      items: [
        ...base.items,
        {
          id: 'att:question:coord-tofu:hg_2',
          tier: 'decision',
          kind: 'ask_human',
          blocking: false,
          headline: '确认测试并发度',
          question: '确认测试并发度',
          defaultText: '保持默认并发',
          createdAt: 1_797_824_150_000,
          source: {
            scope: 'project',
            scopeLabel: 'ToFu',
            conversationId: 'coord-tofu',
            projectPath: '/repo/ToFu',
            guidanceId: 'hg_2',
          },
          actions: ['answer', 'confirm_default', 'open_conversation'],
        },
      ],
      counts: { ...base.counts, decision: 2, actionRequired: 3, total: 4 },
      operations: {
        leads: [
          {
            conversationId: 'coord-tofu',
            role: 'project_coordinator',
            title: 'ToFu Lead',
            projectPath: '/repo/ToFu',
            phase: 'queue_jammed',
            phaseReason: '150 watch events queued behind active run',
            queueDepth: 152,
            inboxUnreadCount: 3,
            queueBreakdown: [{ kind: 'watch', count: 150 }, { kind: 'human', count: 2 }],
            activeWorkers: 1,
            failedWorkers: 2,
            openQuestions: 2,
            dirtyCheckout: true,
            integrationAhead: 4,
            availableActions: ['clear_pending_queue', 'revive_lead', 'sync_integration_branch'],
          },
        ],
        workerFailures: [
          {
            assignmentId: 'asgn-q1',
            workerConversationId: 'worker-q1',
            coordinatorConversationId: 'coord-tofu',
            projectPath: '/repo/ToFu',
            title: '[T1] Quota failure A',
            status: 'failed',
            errorClass: 'quota_exhausted',
            errorSummary: 'Provider quota exhausted (429)',
            updatedAtMs: 1_797_824_350_000,
          },
          {
            assignmentId: 'asgn-q2',
            workerConversationId: 'worker-q2',
            coordinatorConversationId: 'coord-tofu',
            projectPath: '/repo/ToFu',
            title: '[T2] Quota failure B',
            status: 'stalled',
            errorClass: 'quota_exhausted',
            errorSummary: 'Secondary rate limit exceeded',
            updatedAtMs: 1_797_824_360_000,
          },
          {
            assignmentId: 'asgn-o1',
            workerConversationId: 'worker-o1',
            coordinatorConversationId: 'coord-tofu',
            projectPath: '/repo/ToFu',
            title: '[T3] Orphaned worker',
            status: 'orphaned',
            errorClass: 'engine_restart',
            errorSummary: 'Engine restarted while turn was streaming',
            updatedAtMs: 1_797_824_300_000,
          },
        ],
        queueBacklogs: [
          {
            conversationId: 'coord-tofu',
            title: 'ToFu Lead',
            role: 'project_coordinator',
            queueDepth: 152,
            inboxUnreadCount: 3,
            headStatus: 'blocked_gate',
            breakdown: [{ kind: 'watch', count: 150 }, { kind: 'worker_settled', count: 2 }],
          },
        ],
      },
    };
    const store = createAttentionStore({
      read: vi.fn(async () => richSnapshot),
      act: actSpy,
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    const ctrl = mountAttentionCenter(host, {
      store,
      variant: 'embedded',
      translate: (key, vars) => (vars ? `${key}:${JSON.stringify(vars)}` : key),
      now: () => 1_797_824_400_000,
      onOpenConversation: openConvSpy,
    });

    await vi.waitFor(() => {
      expect(host.querySelector('[data-part="triage-bar"]')).not.toBeNull();
    });

    // 1. Decision Triage Bulk Bar + per-item Dismiss
    const bulkConfirmBtn = host.querySelector<HTMLButtonElement>('[data-attention-action="bulk-confirm-default"]')!;
    const bulkDismissBtn = host.querySelector<HTMLButtonElement>('[data-attention-action="bulk-dismiss-questions"]')!;
    bulkConfirmBtn.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(bulkDismissBtn.disabled).toBe(false));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'bulk_confirm_default',
      questionIds: ['hg_1', 'hg_2'],
      conversationId: 'coord-tofu',
    });

    bulkDismissBtn.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(bulkDismissBtn.disabled).toBe(false));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'bulk_dismiss_questions',
      questionIds: ['hg_1', 'hg_2'],
      conversationId: 'coord-tofu',
    });

    const firstDecCard = host.querySelector<HTMLElement>('[data-attention-id="att:question:coord-tofu:hg_1"]')!;
    firstDecCard.querySelector<HTMLButtonElement>('[data-attention-action="dismiss-question"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(3));
    await vi.waitFor(() => expect(firstDecCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'dismiss_question',
      questionId: 'hg_1',
      conversationId: 'coord-tofu',
    });

    // 2. Leads Health Matrix tab
    host.querySelector<HTMLButtonElement>('[data-attention-tab="leads"]')!.click();
    const leadCard = host.querySelector<HTMLElement>('[data-lead-id="coord-tofu"]')!;
    expect(leadCard).not.toBeNull();
    expect(leadCard.dataset.phase).toBe('queue_jammed');
    expect(leadCard.dataset.phaseTone).toBe('danger');
    expect(leadCard.textContent).toContain('150 watch events queued behind active run');
    expect(leadCard.textContent).toContain('watch × 150');

    leadCard.querySelector<HTMLButtonElement>('[data-attention-action="lead-clear-queue"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(4));
    await vi.waitFor(() => expect(leadCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({ action: 'clear_pending_queue', conversationId: 'coord-tofu' });

    leadCard.querySelector<HTMLButtonElement>('[data-attention-action="lead-revive"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(5));
    await vi.waitFor(() => expect(leadCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'revive_lead',
      projectPath: '/repo/ToFu',
      conversationId: 'coord-tofu',
    });

    leadCard.querySelector<HTMLButtonElement>('[data-attention-action="lead-sync-integration"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(6));
    await vi.waitFor(() => expect(leadCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'sync_integration_branch',
      projectPath: '/repo/ToFu',
    });

    leadCard.querySelector<HTMLButtonElement>('[data-attention-action="open-lead-conversation"]')!.click();
    expect(openConvSpy).toHaveBeenCalledTimes(1);
    expect(openConvSpy.mock.calls[0][0].source.conversationId).toBe('coord-tofu');

    // 3. Worker Failure Radar tab (clustered by errorClass, largest cluster first)
    host.querySelector<HTMLButtonElement>('[data-attention-tab="failures"]')!.click();
    const clusters = [...host.querySelectorAll<HTMLElement>('.ac-cluster')];
    expect(clusters.map((c) => c.dataset.errorClass)).toEqual(['quota_exhausted', 'engine_restart']);
    expect(clusters[0].querySelectorAll('[data-assignment-id]')).toHaveLength(2);
    expect(clusters[0].textContent).toContain('Provider quota exhausted (429)');

    const failCard = host.querySelector<HTMLElement>('[data-assignment-id="asgn-q1"]')!;
    failCard.querySelector<HTMLButtonElement>('[data-attention-action="retry-failed-worker"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(7));
    await vi.waitFor(() => expect(failCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'retry_failed_worker',
      assignmentId: 'asgn-q1',
      projectPath: '/repo/ToFu',
      coordinatorConversationId: 'coord-tofu',
    });

    failCard.querySelector<HTMLButtonElement>('[data-attention-action="archive-failed-worker"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(8));
    await vi.waitFor(() => expect(failCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'archive_failed_worker',
      assignmentId: 'asgn-q1',
      projectPath: '/repo/ToFu',
      coordinatorConversationId: 'coord-tofu',
    });

    failCard.querySelector<HTMLButtonElement>('[data-attention-action="open-worker-conversation"]')!.click();
    expect(openConvSpy).toHaveBeenCalledTimes(2);
    expect(openConvSpy.mock.calls[1][0].source.conversationId).toBe('worker-q1');

    // 4. Queue Backlogs tab
    host.querySelector<HTMLButtonElement>('[data-attention-tab="queues"]')!.click();
    const backlogCard = host.querySelector<HTMLElement>('[data-backlog-conv="coord-tofu"]')!;
    expect(backlogCard).not.toBeNull();
    expect(backlogCard.dataset.headStatus).toBe('blocked_gate');
    expect(backlogCard.textContent).toContain('watch × 150');
    expect(backlogCard.textContent).toContain('worker_settled × 2');

    backlogCard.querySelector<HTMLButtonElement>('[data-attention-action="clear-pending-queue"]')!.click();
    await vi.waitFor(() => expect(actSpy).toHaveBeenCalledTimes(9));
    await vi.waitFor(() => expect(backlogCard.getAttribute('aria-busy')).toBe('false'));
    expect(actSpy).toHaveBeenLastCalledWith({
      action: 'clear_pending_queue',
      conversationId: 'coord-tofu',
    });

    ctrl.dispose();
    store.dispose();
    host.remove();
  });

  it('renders Leads tab cleanly without crashing when lead.projectPath is null or empty', async () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const base = buildFixtureSnapshot();
    const snapshotWithNullPath: AttentionSnapshot = {
      ...base,
      items: [],
      operations: {
        leads: [
          {
            conversationId: 'global-router-1',
            title: 'Global Router',
            role: 'global_router',
            projectPath: null as unknown as string,
            phase: 'idle_clean',
            phaseReason: '',
            queueDepth: 0,
            queueBreakdown: [],
            openQuestions: 0,
            inboxUnreadCount: 0,
            activeWorkers: 0,
            failedWorkers: 0,
            dirtyCheckout: false,
            integrationAhead: 0,
            availableActions: [],
          },
        ],
        workerFailures: [],
        queueBacklogs: [],
      },
    };
    const store = createAttentionStore({
      read: vi.fn(async () => snapshotWithNullPath),
      act: vi.fn(async () => ({ ok: true })),
      resolvePush: () => null,
      wakeCoordinator: null,
    });
    const ctrl = mountAttentionCenter(host, {
      store,
      variant: 'embedded',
      translate: (key) => key,
    });
    await vi.waitFor(() => expect(host.querySelector('[data-attention-tab="leads"]')).not.toBeNull());
    host.querySelector<HTMLButtonElement>('[data-attention-tab="leads"]')!.click();
    expect(host.querySelector('[data-lead-id="global-router-1"]')).not.toBeNull();
    ctrl.dispose();
    store.dispose();
    host.remove();
  });
});
