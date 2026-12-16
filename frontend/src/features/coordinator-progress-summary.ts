/** Read-only summaries used before the Coordinator board view is loaded. */
import { t } from '../i18n';
import type {
  CoordinatorProgressBoard,
  CoordinatorProgressState,
  CoordinatorProgressTask,
  CoordinatorProgressTranslation,
  CoordinatorProgressWaitKind,
} from '../api/project-coordination.generated';

type Status = CoordinatorProgressTask['status'];
type ProgressEvidenceRow = NonNullable<CoordinatorProgressState['progressEvidence']>[number];

/** Phases that positively prove an in-progress row has no live Worker acting on it. */
export const STALLED_IN_PROGRESS_PHASES: ReadonlySet<string> = new Set([
  'ready_to_dispatch', 'ended', 'delivered', 'orphaned',
]);

/** Authoritative wait-kind classification for an open task row.
 * Prefers server-projected `progressEvidence.waitKind` when present, falling
 * back to structured blocker + live `openQuestionIds` inspection so offline or
 * summary-seeded views match the backend semantics without guessing. */
export function classifyPendingTask(
  task: CoordinatorProgressTask,
  evidence?: ProgressEvidenceRow,
  openQuestionIds?: ReadonlySet<string>,
): CoordinatorProgressWaitKind | undefined {
  if (task.status === 'in_progress') {
    if (evidence?.waitKind === 'orphaned_dispatch' || evidence?.phase === 'orphaned' || evidence?.live === false) {
      return 'orphaned_dispatch';
    }
    return undefined;
  }
  if (task.status !== 'pending') return undefined;
  if (evidence?.waitKind) return evidence.waitKind;
  const blocker = task.blocker;
  if (blocker) {
    if (blocker.kind === 'needs_external_resource') {
      return 'unavailable' in blocker && blocker.unavailable === true
        ? 'terminal_limit'
        : 'external_resource';
    }
    if (blocker.kind === 'needs_owner_decision') {
      if (evidence?.phase === 'dangling_decision') return 'dangling_decision';
      if (openQuestionIds !== undefined) {
        const qid = typeof blocker.questionId === 'string' ? blocker.questionId.trim() : '';
        return qid && openQuestionIds.has(qid) ? 'owner_decision' : 'dangling_decision';
      }
      return 'owner_decision';
    }
    if (blocker.kind === 'next_action') return 'ready_to_dispatch';
    if (blocker.kind === 'active_dispatch') {
      if (evidence?.phase === 'orphaned' || evidence?.live === false) return 'orphaned_dispatch';
      return 'active_dispatch';
    }
    if (blocker.kind === 'blocked_by_dependency') return 'dependency';
  }
  if (evidence?.phase === 'ready_to_dispatch') return 'ready_to_dispatch';
  if (evidence?.phase === 'dangling_decision') return 'dangling_decision';
  if (evidence?.phase === 'orphaned') return 'orphaned_dispatch';
  if (evidence?.phase === 'limit') return 'terminal_limit';
  return 'unclassified';
}

/** Whether a classified wait kind can be autonomously revived or re-checked via `progress/revive`. */
export function isRevivableWaitKind(kind?: CoordinatorProgressWaitKind): boolean {
  return kind === 'ready_to_dispatch'
    || kind === 'dangling_decision'
    || kind === 'orphaned_dispatch'
    || kind === 'external_resource';
}

export function reviveModeForWaitKind(
  kind?: CoordinatorProgressWaitKind,
): 'all' | 'ready_to_dispatch' | 'dangling_decision' | 'orphaned_dispatch' | 'external_resource' {
  if (kind === 'ready_to_dispatch' || kind === 'dangling_decision' || kind === 'orphaned_dispatch' || kind === 'external_resource') {
    return kind;
  }
  return 'all';
}

/** Concise 1-line plain-language wait explanation for a classified pending row. */
export function pendingTaskWaitDetail(
  task: CoordinatorProgressTask,
  waitKind: CoordinatorProgressWaitKind | undefined,
  say: (text: string) => string = value => value,
): string {
  const blocker = task.blocker;
  if (blocker?.kind === 'needs_external_resource') {
    if ('unavailable' in blocker && blocker.unavailable === true) {
      return [say(blocker.resource), say(blocker.limit)].filter(Boolean).join(' — ');
    }
    const check = 'check' in blocker ? say(blocker.check) : '';
    const ownerAction = 'ownerAction' in blocker && blocker.ownerAction ? say(blocker.ownerAction) : '';
    return [say(blocker.resource), check].filter(Boolean).join(' — ') + (ownerAction ? ` · ${ownerAction}` : '');
  }
  if (blocker?.kind === 'needs_owner_decision') {
    return say(blocker.question);
  }
  if (blocker?.kind === 'next_action') {
    return say(blocker.action);
  }
  if (blocker?.kind === 'blocked_by_dependency') {
    return task.reason ? say(task.reason) : '';
  }
  if (task.reason) return say(task.reason);
  if (waitKind === 'orphaned_dispatch') return t('coordinatorProgress.orphanReason.no_live_worker');
  return task.progress ? say(task.progress) : '';
}

export function coordinatorProgressTally(
  board: CoordinatorProgressBoard,
  progressEvidence?: CoordinatorProgressState['progressEvidence'],
  taskKeys?: readonly string[],
) {
  const count = (status: Status) => board.tasks.filter(task => task.status === status).length;
  const limit = (task: CoordinatorProgressTask) => task.blocker?.kind === 'needs_external_resource'
    && 'unavailable' in task.blocker && task.blocker.unavailable === true;
  const waiting = board.tasks.filter(task => task.status === 'pending' && task.reason && !limit(task)).length;
  let stalled = 0;
  let orphaned = 0;
  if (progressEvidence) {
    const byKey = taskKeys && taskKeys.length === board.tasks.length
      ? new Map(progressEvidence.map(row => [row.taskKey, row]))
      : null;
    const positional = !byKey && progressEvidence.length === board.tasks.length;
    if (byKey || positional) {
      board.tasks.forEach((task, index) => {
        if (task.status !== 'in_progress') return;
        const row = byKey ? byKey.get(taskKeys![index]) : progressEvidence[index];
        if (!row) return;
        if (row.phase === 'orphaned' || row.live === false) {
          orphaned += 1;
          stalled += 1;
        } else if (STALLED_IN_PROGRESS_PHASES.has(row.phase)) {
          stalled += 1;
        }
      });
    }
  }
  return {
    active: Math.max(0, count('in_progress') - stalled),
    ...(stalled > 0 ? { stalled } : {}),
    ...(orphaned > 0 ? { orphaned } : {}),
    pending: count('pending') - waiting,
    waiting,
    finished: count('completed') + count('cancelled'),
    total: board.tasks.length,
  };
}

/** One-line state for the sidebar entry; null when the board says nothing yet. */
export function coordinatorProgressHeadline(
  board: CoordinatorProgressBoard | null,
  progressEvidence?: CoordinatorProgressState['progressEvidence'],
  taskKeys?: readonly string[],
): string | null {
  if (!board || board.tasks.length === 0) return null;
  const tally = coordinatorProgressTally(board, progressEvidence, taskKeys);
  const stalled = tally.stalled ?? 0;
  const orphaned = tally.orphaned ?? 0;
  const otherStalled = Math.max(0, stalled - orphaned);
  const parts: string[] = [];
  if (tally.active > 0) parts.push(t('coordinatorProgress.sidebar.active', { count: tally.active }));
  if (orphaned > 0) parts.push(t('coordinatorProgress.sidebar.orphaned', { count: orphaned }));
  if (otherStalled > 0) parts.push(t('coordinatorProgress.sidebar.stalled', { count: otherStalled }));
  if (parts.length > 0) return parts.join(' · ');
  if (tally.waiting > 0) return t('coordinatorProgress.sidebar.waiting', { count: tally.waiting });
  if (tally.pending > 0) return t('coordinatorProgress.sidebar.pending', { count: tally.pending });
  return t('coordinatorProgress.sidebar.allDone');
}

/** A board text as shown: its display translation when the board carries one. */
export function coordinatorProgressText(translation: CoordinatorProgressTranslation | undefined, text: string): string {
  return translation?.texts.find(entry => entry.source === text)?.text ?? text;
}

