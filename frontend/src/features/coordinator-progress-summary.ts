/** Read-only summaries used before the Coordinator board view is loaded. */
import { t } from '../i18n';
import type {
  CoordinatorProgressBoard, CoordinatorProgressState, CoordinatorProgressTask, CoordinatorProgressTranslation,
} from '../api/project-coordination.generated';

type Status = CoordinatorProgressTask['status'];

/** Phases that positively prove an in-progress row has no live Worker acting on it. */
export const STALLED_IN_PROGRESS_PHASES: ReadonlySet<string> = new Set([
  'ready_to_dispatch', 'ended', 'delivered', 'orphaned',
]);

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

