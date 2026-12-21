/**
 * Pure presentation projection for queued conversation turns and collapsible
 * queue drawer summaries. Zero DOM, timers, or transport state.
 */
import type { ConversationQueueItem } from '../../api/conversation-sync.generated';
import type { ConversationQueueItemViewModel } from './view-model/types';

/** Default collapse ceiling: queues larger than 3 items collapse into one
 * compact summary header so 150+ watch/background items never flood the DOM. */
export const QUEUE_DEFAULT_COLLAPSE_THRESHOLD = 3;

/** Bounded initial row batch when a large queue drawer is expanded. */
export const QUEUE_EXPANDED_PAGE_SIZE = 50;

export type QueueSourceKind =
  | 'watch'
  | 'worker_settled'
  | 'background_command'
  | 'human'
  | 'operator'
  | 'peer'
  | 'workflow'
  | 'goal_continuation'
  | string;

export interface QueueSourceBreakdownItem {
  readonly kind: QueueSourceKind;
  readonly count: number;
}

export interface QueueSummaryPresentation {
  readonly total: number;
  readonly defaultCollapsed: boolean;
  readonly breakdown: readonly QueueSourceBreakdownItem[];
}

function rawItemOf(
  entry: ConversationQueueItemViewModel | ConversationQueueItem,
): ConversationQueueItem {
  return 'source' in entry && entry.source && typeof entry.source === 'object'
    ? entry.source
    : (entry as ConversationQueueItem);
}

/** Classify a queued turn into a concise human/ops source bucket. */
export function classifyQueueSource(
  entry: ConversationQueueItemViewModel | ConversationQueueItem,
): QueueSourceKind {
  const item = rawItemOf(entry);
  if (item.backgroundCommand) return 'background_command';
  const kind = String(item.kind || '').trim().toLowerCase();
  const text = String(item.text || '').trim();
  const queueId = String(item.queueId || '').trim().toLowerCase();

  if (
    kind === 'watch'
    || kind === 'watch_event'
    || queueId.startsWith('watch')
    || /^(?:conversation watch event|watch event|\[watch\])/i.test(text)
  ) {
    return 'watch';
  }
  if (
    kind === 'worker_settled'
    || kind.includes('settled')
    || /^\[?worker[_\s-]*settled\]?/i.test(text)
  ) {
    return 'worker_settled';
  }
  if (kind === 'goal_continuation' || kind === 'autopilot') {
    return 'goal_continuation';
  }
  if (item.isPeerMessage) {
    return item.isPeerHuman ? 'operator' : 'peer';
  }
  if (kind === 'workflow_step') {
    return 'workflow';
  }
  if (kind === 'real' || kind === 'human' || kind === 'user' || !kind) {
    return 'human';
  }
  return kind;
}

/** Summarize a conversation's pending queue into total count, default collapse
 * posture, and source breakdown sorted by count descending. */
export function summarizeQueueBreakdown(
  queue: ReadonlyArray<ConversationQueueItemViewModel | ConversationQueueItem>,
): QueueSummaryPresentation {
  const counts = new Map<string, number>();
  for (const item of queue) {
    const bucket = classifyQueueSource(item);
    counts.set(bucket, (counts.get(bucket) ?? 0) + 1);
  }
  const breakdown: QueueSourceBreakdownItem[] = [...counts.entries()]
    .map(([kind, count]) => ({ kind, count }))
    .sort((a, b) => b.count - a.count || a.kind.localeCompare(b.kind));
  return {
    total: queue.length,
    defaultCollapsed: queue.length > QUEUE_DEFAULT_COLLAPSE_THRESHOLD,
    breakdown,
  };
}
