/** Read-only summaries used before the Coordinator board view is loaded. */
import { t } from '../i18n';
import type {
  CoordinatorProgressBoard, CoordinatorProgressState, CoordinatorProgressTask, CoordinatorProgressTranslation,
} from '../api/project-coordination.generated';

type Status = CoordinatorProgressTask['status'];

/** Phases that positively prove an in-progress row has no live Worker acting on it. */
export const STALLED_IN_PROGRESS_PHASES: ReadonlySet<string> = new Set(['ready_to_dispatch', 'ended', 'delivered']);

export function coordinatorProgressTally(
  board: CoordinatorProgressBoard,
  progressEvidence?: CoordinatorProgressState['progressEvidence'],
) {
  const count = (status: Status) => board.tasks.filter(task => task.status === status).length;
  const limit = (task: CoordinatorProgressTask) => task.blocker?.kind === 'needs_external_resource'
    && 'unavailable' in task.blocker && task.blocker.unavailable === true;
  const waiting = board.tasks.filter(task => task.status === 'pending' && task.reason && !limit(task)).length;
  const stalled = progressEvidence && progressEvidence.length === board.tasks.length
    ? board.tasks.filter((task, index) => task.status === 'in_progress'
        && STALLED_IN_PROGRESS_PHASES.has(progressEvidence[index].phase)).length
    : 0;
  return {
    active: count('in_progress') - stalled,
    ...(stalled > 0 ? { stalled } : {}),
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
): string | null {
  if (!board || board.tasks.length === 0) return null;
  const tally = coordinatorProgressTally(board, progressEvidence);
  const stalled = tally.stalled ?? 0;
  if (tally.active > 0 && stalled > 0) {
    return `${t('coordinatorProgress.sidebar.active', { count: tally.active })} · ${t('coordinatorProgress.sidebar.stalled', { count: stalled })}`;
  }
  if (tally.active > 0) return t('coordinatorProgress.sidebar.active', { count: tally.active });
  if (stalled > 0) return t('coordinatorProgress.sidebar.stalled', { count: stalled });
  if (tally.waiting > 0) return t('coordinatorProgress.sidebar.waiting', { count: tally.waiting });
  if (tally.pending > 0) return t('coordinatorProgress.sidebar.pending', { count: tally.pending });
  return t('coordinatorProgress.sidebar.allDone');
}

/** A board text as shown: its display translation when the board carries one. */
export function coordinatorProgressText(translation: CoordinatorProgressTranslation | undefined, text: string): string {
  return translation?.texts.find(entry => entry.source === text)?.text ?? text;
}

