/**
 * Unified declarative Attention Center surface (`attention-center`).
 *
 * Mounted lazily in Classic Mode (`#attentionDrawer`) and embedded directly as
 * the first tab (`inbox`) of Game UI Mode's Owner Command Desk (`#/world`).
 * Reads from the single shared `AttentionStore` and executes inline mutations
 * through `POST /api/v4/attention/act`, never duplicating backend state.
 */
import './surface.css';
import { t as i18nT } from '../../i18n';
import { toast } from '../../ui';
import {
  getSharedAttentionStore,
  type AttentionStore,
  type AttentionStoreState,
} from '../../core/attention-store';
import type { AttentionActRequest, AttentionItem } from '../../api/endpoint-registry/attention';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderAttentionCenterView,
  tabForTier,
  type AttentionCenterActions,
  type AttentionCenterViewProps,
  type AttentionCenterViewState,
  type AttentionSurfaceVariant,
  type AttentionTab,
} from './view';

export type { AttentionSurfaceVariant, AttentionTab };

export interface AttentionFocusTarget {
  readonly itemId?: string;
  readonly taskKey?: string;
  readonly guidanceId?: string;
  readonly conversationId?: string;
  readonly tab?: AttentionTab;
}

export interface AttentionCenterHostPorts {
  readonly store?: AttentionStore;
  readonly variant?: AttentionSurfaceVariant;
  readonly translate?: (key: string, vars?: Record<string, string | number>) => string;
  readonly now?: () => number;
  readonly onClose?: () => void;
  readonly onOpenConversation?: (item: AttentionItem) => void;
  readonly onLocatePerson?: (conversationId: string) => void;
}

export interface AttentionCenterController {
  focus(target: AttentionFocusTarget): void;
  refresh(): void;
  dispose(): void;
}

const attentionCenterSurface = defineSurface<AttentionCenterViewProps, Record<string, never>>({
  id: 'attention-center',
  owner: 'frontend/src/surfaces/attention-center/index.ts',
  render: (props) => renderAttentionCenterView(props),
});

function findMatchingItem(
  items: readonly AttentionItem[],
  target: AttentionFocusTarget,
): AttentionItem | undefined {
  if (target.itemId) {
    const exact = items.find((it) => it.id === target.itemId);
    if (exact) return exact;
  }
  if (target.guidanceId) {
    const byGuidance = items.find((it) => it.source.guidanceId === target.guidanceId);
    if (byGuidance) return byGuidance;
  }
  if (target.taskKey) {
    const byTask = items.find(
      (it) =>
        it.source.taskKey === target.taskKey
        && (!target.conversationId || it.source.conversationId === target.conversationId),
    );
    if (byTask) return byTask;
  }
  if (target.conversationId) {
    return items.find((it) => it.source.conversationId === target.conversationId);
  }
  return undefined;
}

function syntheticNavItem(
  conversationId: string,
  meta?: { title?: string; projectPath?: string },
): AttentionItem {
  return {
    id: `ops:nav:${conversationId}`,
    tier: 'exception',
    kind: 'owner_attention_record',
    blocking: false,
    headline: meta?.title || conversationId,
    createdAt: 0,
    source: {
      scope: meta?.projectPath ? 'project' : 'conversation',
      scopeLabel: meta?.title || conversationId,
      conversationId,
      ...(meta?.projectPath ? { projectPath: meta.projectPath } : {}),
    },
    actions: ['open_conversation'],
  };
}

export function mountAttentionCenter(
  host: HTMLElement,
  ports: AttentionCenterHostPorts = {},
): AttentionCenterController {
  const store = ports.store ?? getSharedAttentionStore();
  const variant: AttentionSurfaceVariant = ports.variant ?? 'drawer';
  const translate = ports.translate ?? ((key, vars) => i18nT(key as never, vars as never));
  const now = ports.now ?? (() => Date.now());

  let disposed = false;
  let activeTab: AttentionTab = 'action';
  let scopeFilter = 'all';
  let focusedItemId: string | null = null;
  let pendingFocus: AttentionFocusTarget | null = null;
  const drafts = new Map<string, string>();
  const openReplyIds = new Set<string>();
  const itemErrors = new Map<string, string>();

  let storeState: AttentionStoreState = store.getState();
  let handle: SurfaceHandle<AttentionCenterViewProps> | null = null;

  const scrollFocusedCard = (itemId: string): void => {
    queueMicrotask(() => {
      if (disposed) return;
      const selector = `[data-attention-id="${typeof CSS !== 'undefined' && typeof CSS.escape === 'function' ? CSS.escape(itemId) : itemId.replace(/"/g, '\\"')}"]`;
      const card = host.querySelector<HTMLElement>(selector);
      card?.scrollIntoView?.({ behavior: 'smooth', block: 'nearest' });
    });
  };

  const applyFocusTarget = (target: AttentionFocusTarget): boolean => {
    if (target.tab) {
      activeTab = target.tab;
      scopeFilter = 'all';
      if (!target.itemId && !target.guidanceId && !target.taskKey && !target.conversationId) {
        focusedItemId = null;
        pendingFocus = null;
        paint();
        return true;
      }
    }
    const matched = findMatchingItem(storeState.snapshot.items, target);
    if (!matched) return false;
    activeTab = tabForTier(matched.tier);
    scopeFilter = 'all';
    focusedItemId = matched.id;
    pendingFocus = null;
    paint();
    scrollFocusedCard(matched.id);
    return true;
  };

  const runActionByKey = async (
    busyKey: string,
    payload: AttentionActRequest,
    successKey: string,
    opts?: { clearDraft?: boolean; closeReply?: boolean },
  ): Promise<void> => {
    itemErrors.delete(busyKey);
    paint();
    try {
      await store.act(busyKey, payload);
      if (disposed) return;
      if (opts?.clearDraft) drafts.delete(busyKey);
      if (opts?.closeReply) openReplyIds.delete(busyKey);
      toast(translate(successKey), { variant: 'success' });
      paint();
    } catch (err) {
      if (disposed) return;
      const message = err instanceof Error && err.message
        ? err.message
        : translate('attention.actionFailed');
      itemErrors.set(busyKey, message);
      toast(message, { variant: 'warning' });
      paint();
    }
  };

  const runAction = (
    item: AttentionItem,
    payload: AttentionActRequest,
    successKey: string,
    opts?: { clearDraft?: boolean; closeReply?: boolean },
  ): Promise<void> => runActionByKey(item.id, payload, successKey, opts);

  const actions: AttentionCenterActions = {
    onSelectTab: (tab) => {
      activeTab = tab;
      scopeFilter = 'all';
      paint();
    },
    onSelectScope: (key) => {
      scopeFilter = key;
      paint();
    },
    onRefresh: () => {
      void store.refresh(true);
    },
    onClose: ports.onClose,
    onDraftChange: (itemId, value) => {
      drafts.set(itemId, value);
      paint();
    },
    onToggleReplyBox: (itemId) => {
      if (openReplyIds.has(itemId)) openReplyIds.delete(itemId);
      else openReplyIds.add(itemId);
      paint();
    },
    onAnswerOption: (item, answerText) => {
      if (item.kind !== 'ask_human' && item.kind !== 'request_user_decision') return;
      if (!item.source.conversationId || !item.source.guidanceId) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'answer',
          conversationId: item.source.conversationId,
          guidanceId: item.source.guidanceId,
          response: answerText,
        },
        'attention.toast.answered',
        { clearDraft: true, closeReply: true },
      );
    },
    onAnswerFreeText: (item) => {
      if (item.kind !== 'ask_human' && item.kind !== 'request_user_decision') return;
      const text = (drafts.get(item.id) || '').trim();
      if (!text || !item.source.conversationId || !item.source.guidanceId) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'answer',
          conversationId: item.source.conversationId,
          guidanceId: item.source.guidanceId,
          response: text,
        },
        'attention.toast.answered',
        { clearDraft: true, closeReply: true },
      );
    },
    onConfirmDefault: (item) => {
      if (item.kind !== 'ask_human' && item.kind !== 'request_user_decision') return;
      if (!item.source.conversationId || !item.source.guidanceId) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'confirm_default',
          conversationId: item.source.conversationId,
          guidanceId: item.source.guidanceId,
        },
        'attention.toast.defaultConfirmed',
      );
    },
    onDismissQuestion: (item) => {
      if (item.kind !== 'ask_human' && item.kind !== 'request_user_decision') return;
      if (!item.source.guidanceId) return;
      void runAction(
        item,
        {
          action: 'dismiss_question',
          questionId: item.source.guidanceId,
          ...(item.source.conversationId ? { conversationId: item.source.conversationId } : {}),
        },
        'attention.toast.questionDismissed',
      );
    },
    onBulkConfirmDefault: (questionIds, conversationId) => {
      void runActionByKey(
        'op:bulk_confirm_default',
        {
          action: 'bulk_confirm_default',
          ...(questionIds.length ? { questionIds } : {}),
          ...(conversationId ? { conversationId } : {}),
        },
        'attention.toast.bulkConfirmed',
      );
    },
    onBulkDismissQuestions: (questionIds, conversationId) => {
      void runActionByKey(
        'op:bulk_dismiss_questions',
        {
          action: 'bulk_dismiss_questions',
          ...(questionIds.length ? { questionIds } : {}),
          ...(conversationId ? { conversationId } : {}),
        },
        'attention.toast.bulkDismissed',
      );
    },
    onApprove: (item) => {
      if (item.kind === 'write_approval' && item.source.approvalId) {
        void runAction(
          item,
          { kind: 'write_approval', action: 'approve', approvalId: item.source.approvalId },
          'attention.toast.approved',
        );
      } else if (item.kind === 'lifecycle_approval' && item.source.approvalId) {
        void runAction(
          item,
          { kind: 'lifecycle_approval', action: 'approve', approvalId: item.source.approvalId },
          'attention.toast.approved',
        );
      } else if (item.kind === 'outbox_draft' && item.source.itemId) {
        void runAction(
          item,
          { kind: 'outbox_draft', action: 'approve', itemId: item.source.itemId },
          'attention.toast.sent',
        );
      }
    },
    onDeny: (item) => {
      if (item.kind === 'write_approval' && item.source.approvalId) {
        void runAction(
          item,
          { kind: 'write_approval', action: 'deny', approvalId: item.source.approvalId },
          'attention.toast.denied',
        );
      } else if (item.kind === 'lifecycle_approval' && item.source.approvalId) {
        void runAction(
          item,
          { kind: 'lifecycle_approval', action: 'deny', approvalId: item.source.approvalId },
          'attention.toast.denied',
        );
      } else if (item.kind === 'outbox_draft' && item.source.itemId) {
        void runAction(
          item,
          { kind: 'outbox_draft', action: 'discard', itemId: item.source.itemId },
          'attention.toast.discarded',
        );
      }
    },
    onSendStdin: (item, eof) => {
      if (item.kind !== 'stdin_request' || !item.source.stdinId) return;
      const input = drafts.get(item.id) ?? '';
      void runAction(
        item,
        {
          kind: 'stdin_request',
          action: eof ? 'send_eof' : 'send_stdin',
          stdinId: item.source.stdinId,
          ...(item.source.conversationId ? { conversationId: item.source.conversationId } : {}),
          ...(eof ? {} : { input }),
        },
        eof ? 'attention.toast.eofSent' : 'attention.toast.stdinSent',
        { clearDraft: true },
      );
    },
    onResolveRedline: (item, optionId) => {
      if (item.kind !== 'dag_redline' || !item.source.projectPath || !item.source.decisionId) return;
      void runAction(
        item,
        {
          kind: 'dag_redline',
          action: 'resolve',
          projectPath: item.source.projectPath,
          decisionId: item.source.decisionId,
          chosenOptionId: optionId,
        },
        'attention.toast.answered',
      );
    },
    onRecheck: (item) => {
      if (item.kind !== 'board_owner_action' && item.kind !== 'dangling_decision') return;
      if (!item.source.projectPath) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'recheck',
          projectPath: item.source.projectPath,
          ...(item.source.taskKey ? { taskKey: item.source.taskKey } : {}),
        },
        'attention.toast.recheckTriggered',
      );
    },
    onSendReply: (item) => {
      if (
        item.kind !== 'board_owner_action'
        && item.kind !== 'dangling_decision'
        && item.kind !== 'overdue_commitment'
        && item.kind !== 'blocked_report'
        && item.kind !== 'decision_report'
      ) {
        return;
      }
      const message = (drafts.get(item.id) || '').trim();
      if (!message || !item.source.conversationId) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'reply',
          conversationId: item.source.conversationId,
          message,
          ...(item.source.taskTitle ? { taskTitle: item.source.taskTitle } : {}),
          ...(item.source.taskKey ? { taskKey: item.source.taskKey } : {}),
        },
        'attention.toast.directiveSent',
        { clearDraft: true, closeReply: true },
      );
    },
    onMarkRead: (item) => {
      if (
        item.kind !== 'blocked_report'
        && item.kind !== 'decision_report'
        && item.kind !== 'delivery_report'
      ) {
        return;
      }
      if (!item.source.projectPath || !item.source.conversationId || !item.source.turnId) return;
      void runAction(
        item,
        {
          kind: item.kind,
          action: 'mark_read',
          projectPath: item.source.projectPath,
          conversationId: item.source.conversationId,
          turnId: item.source.turnId,
          ...(item.source.bindingRevision !== undefined ? { bindingRevision: item.source.bindingRevision } : {}),
        },
        'attention.toast.markedRead',
      );
    },
    onAcknowledge: (item) => {
      if (item.kind !== 'owner_attention_record' || !item.source.recordId) return;
      void runAction(
        item,
        {
          kind: 'owner_attention_record',
          action: 'acknowledge',
          recordId: item.source.recordId,
        },
        'attention.toast.acknowledged',
      );
    },
    onClearPendingQueue: (conversationId) => {
      if (!conversationId) return;
      void runActionByKey(
        `op:clear_queue:${conversationId}`,
        { action: 'clear_pending_queue', conversationId },
        'attention.toast.queueCleared',
      );
    },
    onReviveLead: (lead) => {
      void runActionByKey(
        `op:lead:${lead.conversationId}`,
        {
          action: 'revive_lead',
          projectPath: lead.projectPath,
          conversationId: lead.conversationId,
        },
        'attention.toast.leadRevived',
      );
    },
    onSyncIntegrationBranch: (projectPath, busyKey) => {
      if (!projectPath) return;
      void runActionByKey(
        busyKey,
        { action: 'sync_integration_branch', projectPath },
        'attention.toast.integrationSynced',
      );
    },
    onRetryFailedWorker: (failure) => {
      void runActionByKey(
        `op:worker:${failure.assignmentId}`,
        {
          action: 'retry_failed_worker',
          assignmentId: failure.assignmentId,
          projectPath: failure.projectPath,
          ...(failure.coordinatorConversationId ? { coordinatorConversationId: failure.coordinatorConversationId } : {}),
        },
        'attention.toast.workerRetried',
      );
    },
    onArchiveFailedWorker: (failure) => {
      void runActionByKey(
        `op:worker:${failure.assignmentId}`,
        {
          action: 'archive_failed_worker',
          assignmentId: failure.assignmentId,
          projectPath: failure.projectPath,
          ...(failure.coordinatorConversationId ? { coordinatorConversationId: failure.coordinatorConversationId } : {}),
        },
        'attention.toast.workerArchived',
      );
    },
    onOpenConversation: ports.onOpenConversation,
    onOpenOpsConversation: ports.onOpenConversation
      ? (conversationId, meta) => {
          ports.onOpenConversation?.(syntheticNavItem(conversationId, meta));
        }
      : undefined,
    onLocatePerson: ports.onLocatePerson,
  };

  const buildProps = (): AttentionCenterViewProps => {
    const viewState: AttentionCenterViewState = {
      tab: activeTab,
      scopeFilter,
      focusedItemId,
      drafts,
      openReplyIds,
      itemErrors,
      busyItemIds: storeState.busyItemIds,
    };
    return {
      variant,
      status: storeState.status,
      error: storeState.error,
      items: storeState.snapshot.items,
      counts: storeState.counts,
      operations: storeState.operations,
      now: now(),
      state: viewState,
      actions,
      canLocatePerson: typeof ports.onLocatePerson === 'function',
      t: translate,
    };
  };

  const paint = (): void => {
    if (disposed || !handle) return;
    handle.update(buildProps());
  };

  handle = attentionCenterSurface.mount(host, buildProps(), {});

  const unsub = store.subscribe((nextState) => {
    storeState = nextState;
    if (pendingFocus) {
      if (applyFocusTarget(pendingFocus)) return;
    }
    paint();
  });

  const onLangChange = () => paint();
  if (typeof window !== 'undefined') {
    window.addEventListener('tofu:language-change', onLangChange);
  }

  store.connect();

  return {
    focus(target) {
      if (disposed) return;
      pendingFocus = target;
      if (!applyFocusTarget(target)) {
        paint();
        void store.refresh(true);
      }
    },
    refresh() {
      if (!disposed) void store.refresh(true);
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      unsub();
      if (typeof window !== 'undefined') {
        window.removeEventListener('tofu:language-change', onLangChange);
      }
      handle?.dispose();
      handle = null;
    },
  };
}
