/** Unified owner Attention Center endpoint facade (`GET /api/v4/attention`, `POST /api/v4/attention/act`). */
import type { EndpointPorts } from './contracts';

export type AttentionTier =
  | 'blocking_gate'
  | 'decision'
  | 'owner_action'
  | 'exception'
  | 'deliverable';

export type AttentionKind =
  | 'ask_human'
  | 'request_user_decision'
  | 'write_approval'
  | 'stdin_request'
  | 'board_owner_action'
  | 'dangling_decision'
  | 'overdue_commitment'
  | 'blocked_report'
  | 'decision_report'
  | 'delivery_report'
  | 'dag_redline'
  | 'lifecycle_approval'
  | 'outbox_draft'
  | 'owner_attention_record';

export type AttentionScopeKind =
  | 'global_router'
  | 'watchdog'
  | 'project'
  | 'conversation'
  | 'system'
  | 'channel';

export interface AttentionOption {
  readonly id: string;
  readonly label: string;
  readonly description?: string;
}

export interface AttentionSource {
  readonly scope: AttentionScopeKind;
  readonly scopeLabel: string;
  readonly conversationId?: string;
  readonly projectPath?: string;
  readonly turnId?: string;
  readonly ordinal?: number;
  readonly guidanceId?: string;
  readonly hasLiveGate?: boolean;
  readonly approvalId?: string;
  readonly stdinId?: string;
  readonly toolName?: string;
  readonly taskKey?: string;
  readonly taskTitle?: string;
  readonly dueAt?: number;
  readonly slips?: number;
  readonly bindingRevision?: number;
  readonly reportKind?: string;
  readonly decisionId?: string;
  readonly taskNodeId?: string;
  readonly lifecycleAction?: string;
  readonly itemId?: string;
  readonly thread?: string;
  readonly recordId?: string;
  readonly attentionKind?: string;
  readonly terminalTaskCount?: number;
}

export interface AttentionItem {
  readonly id: string;
  readonly tier: AttentionTier;
  readonly kind: AttentionKind;
  readonly blocking: boolean;
  readonly headline: string;
  readonly question?: string;
  readonly whatToDo?: string;
  readonly context?: string;
  readonly checkCondition?: string;
  readonly responseType?: string;
  readonly options?: ReadonlyArray<AttentionOption | string>;
  readonly defaultText?: string;
  readonly recommendation?: string;
  readonly createdAt: number;
  readonly source: AttentionSource;
  readonly actions: readonly string[];
}

export interface AttentionCounts {
  readonly blockingGate: number;
  readonly decision: number;
  readonly ownerAction: number;
  readonly exception: number;
  readonly deliverable: number;
  readonly actionRequired: number;
  readonly updates: number;
  readonly total: number;
}

export type AttentionLeadRole = 'global_router' | 'project_coordinator' | 'watchdog';

export type AttentionLeadPhase =
  | 'running'
  | 'waiting_human_gate'
  | 'blocked_dirty_checkout'
  | 'blocked_owner_decision'
  | 'blocked_external'
  | 'queue_jammed'
  | 'goal_gap_ready'
  | 'idle_clean'
  | 'stalled_fault';

export interface AttentionQueueBreakdownItem {
  readonly kind: string;
  readonly count: number;
}

export interface AttentionLeadHealth {
  readonly conversationId: string;
  readonly role: AttentionLeadRole;
  readonly title: string;
  readonly projectPath: string;
  readonly phase: AttentionLeadPhase;
  readonly phaseReason: string;
  readonly queueDepth: number;
  readonly inboxUnreadCount: number;
  readonly queueBreakdown: readonly AttentionQueueBreakdownItem[];
  readonly activeWorkers: number;
  readonly failedWorkers: number;
  readonly openQuestions: number;
  readonly dirtyCheckout: boolean;
  readonly integrationAhead: number;
  readonly availableActions: readonly string[];
}

export type AttentionWorkerFailureStatus = 'failed' | 'orphaned' | 'stalled';

export interface AttentionWorkerFailure {
  readonly assignmentId: string;
  readonly workerConversationId: string;
  readonly coordinatorConversationId: string;
  readonly projectPath: string;
  readonly title: string;
  readonly status: AttentionWorkerFailureStatus;
  readonly errorClass: string;
  readonly errorSummary: string;
  readonly updatedAtMs: number;
}

export type AttentionQueueBacklogRole =
  | 'global_router'
  | 'project_coordinator'
  | 'watchdog'
  | 'chat';

export type AttentionQueueHeadStatus = 'running' | 'leased' | 'idle' | 'blocked_gate';

export interface AttentionQueueBacklog {
  readonly conversationId: string;
  readonly title: string;
  readonly role: AttentionQueueBacklogRole;
  readonly queueDepth: number;
  readonly inboxUnreadCount: number;
  readonly headStatus: AttentionQueueHeadStatus;
  readonly breakdown: readonly AttentionQueueBreakdownItem[];
}

export interface AttentionOperationsSnapshot {
  readonly leads: readonly AttentionLeadHealth[];
  readonly workerFailures: readonly AttentionWorkerFailure[];
  readonly queueBacklogs: readonly AttentionQueueBacklog[];
}

export interface AttentionSnapshot {
  readonly generatedAt: number;
  readonly items: readonly AttentionItem[];
  readonly counts: AttentionCounts;
  readonly operations?: AttentionOperationsSnapshot;
}

export type AttentionActRequest =
  | {
      readonly kind: 'ask_human' | 'request_user_decision';
      readonly action: 'answer';
      readonly conversationId: string;
      readonly guidanceId: string;
      readonly response: string;
    }
  | {
      readonly kind: 'ask_human' | 'request_user_decision';
      readonly action: 'confirm_default';
      readonly conversationId: string;
      readonly guidanceId: string;
    }
  | {
      readonly kind: 'write_approval';
      readonly action: 'approve' | 'deny';
      readonly approvalId: string;
    }
  | {
      readonly kind: 'stdin_request';
      readonly action: 'send_stdin' | 'send_eof';
      readonly stdinId: string;
      readonly conversationId?: string;
      readonly input?: string;
    }
  | {
      readonly kind: 'board_owner_action' | 'dangling_decision';
      readonly action: 'recheck';
      readonly projectPath: string;
      readonly taskKey?: string;
      readonly reason?: string;
    }
  | {
      readonly kind:
        | 'board_owner_action'
        | 'dangling_decision'
        | 'overdue_commitment'
        | 'blocked_report'
        | 'decision_report';
      readonly action: 'reply';
      readonly conversationId: string;
      readonly message: string;
      readonly taskTitle?: string;
      readonly taskKey?: string;
    }
  | {
      readonly kind: 'dag_redline';
      readonly action: 'resolve';
      readonly projectPath: string;
      readonly decisionId: string;
      readonly chosenOptionId: string;
    }
  | {
      readonly kind: 'lifecycle_approval';
      readonly action: 'approve' | 'deny';
      readonly approvalId: string;
    }
  | {
      readonly kind: 'outbox_draft';
      readonly action: 'approve' | 'discard';
      readonly itemId: string;
    }
  | {
      readonly kind: 'blocked_report' | 'decision_report' | 'delivery_report';
      readonly action: 'mark_read';
      readonly projectPath: string;
      readonly conversationId: string;
      readonly turnId: string;
      readonly bindingRevision?: number;
    }
  | {
      readonly kind: 'owner_attention_record';
      readonly action: 'acknowledge';
      readonly recordId: string;
    }
  | {
      readonly action: 'clear_pending_queue';
      readonly conversationId: string;
    }
  | {
      readonly action: 'dismiss_question';
      readonly questionId: string;
      readonly conversationId?: string;
      readonly reason?: string;
    }
  | {
      readonly action: 'bulk_confirm_default';
      readonly questionIds?: readonly string[];
      readonly conversationId?: string;
    }
  | {
      readonly action: 'bulk_dismiss_questions';
      readonly questionIds?: readonly string[];
      readonly conversationId?: string;
      readonly reason?: string;
    }
  | {
      readonly action: 'retry_failed_worker';
      readonly assignmentId: string;
      readonly projectPath: string;
      readonly coordinatorConversationId?: string;
    }
  | {
      readonly action: 'archive_failed_worker';
      readonly assignmentId: string;
      readonly projectPath: string;
      readonly coordinatorConversationId?: string;
    }
  | {
      readonly action: 'bulk_archive_failed_workers';
      readonly projectPath?: string;
      readonly assignmentIds?: readonly string[];
    }
  | {
      readonly action: 'revive_lead';
      readonly projectPath: string;
      readonly conversationId: string;
      readonly reason?: string;
    }
  | {
      readonly action: 'sync_integration_branch';
      readonly projectPath: string;
    };

export const EMPTY_ATTENTION_COUNTS: AttentionCounts = Object.freeze({
  blockingGate: 0,
  decision: 0,
  ownerAction: 0,
  exception: 0,
  deliverable: 0,
  actionRequired: 0,
  updates: 0,
  total: 0,
});

export const EMPTY_ATTENTION_OPERATIONS: AttentionOperationsSnapshot = Object.freeze({
  leads: Object.freeze([]),
  workerFailures: Object.freeze([]),
  queueBacklogs: Object.freeze([]),
});

export const EMPTY_ATTENTION_SNAPSHOT: AttentionSnapshot = Object.freeze({
  generatedAt: 0,
  items: Object.freeze([]),
  counts: EMPTY_ATTENTION_COUNTS,
  operations: EMPTY_ATTENTION_OPERATIONS,
});

export function createAttentionEndpoints(ports: EndpointPorts) {
  const { get, post, newIdempotencyKey } = ports;
  return {
    read: (opts?: { signal?: AbortSignal }) =>
      get<AttentionSnapshot>('/api/v4/attention', {
        coalesce: true,
        onError: 'throw',
        ...(opts?.signal ? { signal: opts.signal } : {}),
      }),
    act: (
      payload: AttentionActRequest,
      opts?: { idempotencyKey?: string; signal?: AbortSignal },
    ) =>
      post<Record<string, unknown>>('/api/v4/attention/act', payload, {
        onError: 'throw',
        headers: {
          'Idempotency-Key': opts?.idempotencyKey || newIdempotencyKey(),
        },
        ...(opts?.signal ? { signal: opts.signal } : {}),
      }),
  };
}
