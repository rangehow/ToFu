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
});
