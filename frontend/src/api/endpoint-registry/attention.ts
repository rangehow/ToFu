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

export interface AttentionSnapshot {
  readonly generatedAt: number;
  readonly items: readonly AttentionItem[];
  readonly counts: AttentionCounts;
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

export const EMPTY_ATTENTION_SNAPSHOT: AttentionSnapshot = Object.freeze({
  generatedAt: 0,
  items: Object.freeze([]),
  counts: EMPTY_ATTENTION_COUNTS,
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
