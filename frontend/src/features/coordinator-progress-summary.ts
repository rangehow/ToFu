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
type Blocker = NonNullable<CoordinatorProgressTask['blocker']>;
type ProgressEvidenceRow = NonNullable<CoordinatorProgressState['progressEvidence']>[number];

/** A terminal limit: the external resource cannot be obtained now. It is never a wait. */
export function coordinatorTaskLimit(blocker?: Blocker): boolean {
  return blocker?.kind === 'needs_external_resource' && 'unavailable' in blocker && blocker.unavailable === true;
}

/** Board rows, history and summaries share the same display status. */
export function coordinatorTaskStatus(
  status: Status, reason?: string, blocker?: Blocker,
): Status | 'waiting' | 'limited' {
  if (coordinatorTaskLimit(blocker)) return 'limited';
  if (status !== 'pending') return status;
  return reason || blocker ? 'waiting' : status;
}

/** Phases that positively prove an in-progress row has no live Worker acting on it. */
export const STALLED_IN_PROGRESS_PHASES: ReadonlySet<string> = new Set([
  'ready_to_dispatch', 'ended', 'delivered', 'orphaned',
]);

/** Positive orphan evidence: the backend proved this row's linked Worker
 * assignment has no live job or was lost (`phase: 'orphaned'` or
 * `waitKind: 'orphaned_dispatch'`). A row with no linked assignment also has
 * `live: false` (`phase: 'unverified'`), so `live` alone never proves an
 * orphan. */
export function isOrphanedProgressEvidence(
  evidence?: Pick<ProgressEvidenceRow, 'phase' | 'waitKind'>,
): boolean {
  return evidence?.phase === 'orphaned' || evidence?.waitKind === 'orphaned_dispatch';
}

/** Server-projected task-key buckets (`progressState.stalledTaskKeys`,
 * `orphanedTaskKeys`, `unverifiedTaskKeys`). When supplied they are the single
 * authority for the in-progress split; local evidence rows are only the
 * offline fallback. */
export interface CoordinatorProgressKeyBuckets {
  stalledTaskKeys?: readonly string[];
  orphanedTaskKeys?: readonly string[];
  unverifiedTaskKeys?: readonly string[];
}

/** Words that make a `next_action` generic: mirrors NON_ACTION_WORDS in
 * packages/tofu-turn-lifecycle/src/progress.rs. */
const NON_ACTION_WORDS: ReadonlySet<string> = new Set([
  'a', 'an', 'and', 'as', 'before', 'continue', 'follow', 'handle', 'it', 'keep', 'later',
  'monitor', 'more', 'need', 'needs', 'on', 'ongoing', 'proceed', 'review', 'same', 'still',
  'stay', 'the', 'then', 'this', 'to', 'up', 'wait', 'waiting', 'work',
]);

/** Mirrors `generic_action` in packages/tofu-turn-lifecycle/src/progress.rs. */
function genericNextAction(action: string): boolean {
  const words = action.toLowerCase().match(/[a-z']+/g) ?? [];
  return words.length > 0 && words.every(word => NON_ACTION_WORDS.has(word));
}

/** Mirrors `blocker_requires_owner_reply` in packages/tofu-turn-lifecycle/src/progress.rs. */
export function blockerRequiresOwnerAction(blocker?: Blocker): boolean {
  if (!blocker || blocker.kind !== 'needs_external_resource') return false;
  if ('unavailable' in blocker && blocker.unavailable === true) return false;
  const ownerAction = ('ownerAction' in blocker ? blocker.ownerAction : '') || '';
  const hay = `${ownerAction} ${blocker.resource}`.toLowerCase();
  if (!hay.trim()) return false;
  const needles = [
    'owner', 'reply', 'confirm', 'decide', 'decision', 'approve', 'choose',
    'provide', 'credential', 'token', 'api key', 'secret', 'login', 'sign in',
    'rotate', 'grant', 'authorize', 'authorization', 'deposit', 'payment',
    'billing', 'top up', 'top-up', 'recharge', 'clear', 'commit', 'stash',
    '拍板', '确认', '回复', '审批', '授权', '登录', '提供', '充值', '选择',
    '决定', '移走', '提交', '放弃', '处理',
  ];
  return needles.some(needle => hay.includes(needle));
}

/** Human-first breakdown of a typed blocker so UI surfaces put what the owner
 * must do first and tuck raw technical check commands inside a collapsible disclosure. */
export function coordinatorBlockerParts(
  blocker?: Blocker,
  say: (text: string) => string = value => value,
): { primary?: string; context?: string; check?: string } {
  if (!blocker) return {};
  if (blocker.kind === 'needs_external_resource') {
    if ('unavailable' in blocker && blocker.unavailable === true) {
      return {
        primary: [say(blocker.resource), say(blocker.limit)].filter(Boolean).join(' — '),
      };
    }
    const ownerAction = 'ownerAction' in blocker && blocker.ownerAction ? say(blocker.ownerAction).trim() : '';
    const resource = say(blocker.resource).trim();
    const check = 'check' in blocker && blocker.check ? say(blocker.check).trim() : '';
    if (ownerAction) {
      return {
        primary: ownerAction,
        ...(resource ? { context: resource } : {}),
        ...(check ? { check } : {}),
      };
    }
    return {
      primary: resource || check || undefined,
      ...(resource && check ? { check } : {}),
    };
  }
  if (blocker.kind === 'needs_owner_decision') {
    return { primary: say(blocker.question) };
  }
  if (blocker.kind === 'next_action') {
    return { primary: say(blocker.action) };
  }
  return {};
}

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
    return isOrphanedProgressEvidence(evidence) ? 'orphaned_dispatch' : undefined;
  }
  if (task.status !== 'pending') return undefined;
  if (evidence?.waitKind) return evidence.waitKind;
  const blocker = task.blocker;
  if (blocker) {
    if (blocker.kind === 'needs_external_resource') {
      if (coordinatorTaskLimit(blocker)) return 'terminal_limit';
      return blockerRequiresOwnerAction(blocker) ? 'owner_action' : 'external_resource';
    }
    if (blocker.kind === 'needs_owner_decision') {
      if (evidence?.phase === 'dangling_decision') return 'dangling_decision';
      if (openQuestionIds !== undefined) {
        const qid = typeof blocker.questionId === 'string' ? blocker.questionId.trim() : '';
        return qid && openQuestionIds.has(qid) ? 'owner_decision' : 'dangling_decision';
      }
      return 'owner_decision';
    }
    if (blocker.kind === 'next_action') {
      // Mirrors classify_pending_wait_kind: a generic or idle next action names
      // no concrete work, so it stays unclassified instead of dispatch-ready.
      return evidence?.phase === 'idle' || genericNextAction(blocker.action)
        ? 'unclassified'
        : 'ready_to_dispatch';
    }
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

/** Whether a classified wait kind can be autonomously revived or re-checked via `progress/revive`.
 * Note: `owner_action` is NEVER autonomously revived (only explicitly re-checked after owner confirmation). */
export function isRevivableWaitKind(kind?: CoordinatorProgressWaitKind): boolean {
  return kind === 'ready_to_dispatch'
    || kind === 'dangling_decision'
    || kind === 'orphaned_dispatch'
    || kind === 'external_resource';
}

export function reviveModeForWaitKind(
  kind?: CoordinatorProgressWaitKind,
): 'all' | 'ready_to_dispatch' | 'dangling_decision' | 'orphaned_dispatch' | 'external_resource' | 'owner_action' {
  if (
    kind === 'ready_to_dispatch'
    || kind === 'dangling_decision'
    || kind === 'orphaned_dispatch'
    || kind === 'external_resource'
    || kind === 'owner_action'
  ) {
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
    const parts = coordinatorBlockerParts(blocker, say);
    if (parts.primary && parts.context) {
      return `${parts.primary} · ${parts.context}`;
    }
    return parts.primary || parts.check || '';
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
  keyBuckets?: CoordinatorProgressKeyBuckets,
) {
  const counts = { in_progress: 0, pending: 0, waiting: 0, limited: 0, completed: 0, cancelled: 0 };
  const keyed = taskKeys?.length === board.tasks.length ? taskKeys : undefined;
  const byKey = progressEvidence && keyed
    ? new Map(progressEvidence.map(row => [row.taskKey, row]))
    : null;
  const positional = progressEvidence?.length === board.tasks.length ? progressEvidence : undefined;
  const authoritative = keyed !== undefined && (keyBuckets?.stalledTaskKeys !== undefined
    || keyBuckets?.orphanedTaskKeys !== undefined || keyBuckets?.unverifiedTaskKeys !== undefined);
  const stalledKeys = new Set(keyBuckets?.stalledTaskKeys ?? []);
  const orphanedKeys = new Set(keyBuckets?.orphanedTaskKeys ?? []);
  const unverifiedKeys = new Set(keyBuckets?.unverifiedTaskKeys ?? []);
  let stalled = 0;
  let orphaned = 0;
  board.tasks.forEach((task, index) => {
    const status = coordinatorTaskStatus(task.status, task.reason, task.blocker);
    counts[status]++;
    if (status !== 'in_progress') return;
    if (authoritative) {
      const key = keyed![index];
      // Unverified means unknown ownership, never positively stalled or orphaned.
      if (unverifiedKeys.has(key)) return;
      const isOrphan = orphanedKeys.has(key);
      if (isOrphan) orphaned += 1;
      if (isOrphan || stalledKeys.has(key)) stalled += 1;
      return;
    }
    const row = keyed ? byKey?.get(keyed[index]) : positional?.[index];
    if (!row) return;
    if (isOrphanedProgressEvidence(row)) {
      orphaned += 1;
      stalled += 1;
    } else if (STALLED_IN_PROGRESS_PHASES.has(row.phase)) {
      stalled += 1;
    }
  });
  return {
    active: counts.in_progress - stalled,
    ...(stalled > 0 ? { stalled } : {}),
    ...(orphaned > 0 ? { orphaned } : {}),
    pending: counts.pending,
    waiting: counts.waiting,
    ...(counts.limited > 0 ? { limited: counts.limited } : {}),
    finished: counts.completed + counts.cancelled,
    total: board.tasks.length,
  };
}

/** The sidebar shows the leading group. The board also lists each remaining open group. */
export function coordinatorProgressHeadline(
  board: CoordinatorProgressBoard | null,
  progressEvidence?: CoordinatorProgressState['progressEvidence'],
  taskKeys?: readonly string[],
  surface: 'sidebar' | 'board' = 'sidebar',
  keyBuckets?: CoordinatorProgressKeyBuckets,
): string | null {
  if (!board || board.tasks.length === 0) return null;
  const tally = coordinatorProgressTally(board, progressEvidence, taskKeys, keyBuckets);
  const stalled = tally.stalled ?? 0;
  const orphaned = tally.orphaned ?? 0;
  const otherStalled = Math.max(0, stalled - orphaned);
  const parts: string[] = [];
  if (tally.active > 0) parts.push(t('coordinatorProgress.sidebar.active', { count: tally.active }));
  if (orphaned > 0) parts.push(t('coordinatorProgress.sidebar.orphaned', { count: orphaned }));
  if (otherStalled > 0) parts.push(t('coordinatorProgress.sidebar.stalled', { count: otherStalled }));
  const showNext = () => surface === 'board' || parts.length === 0;
  if (tally.waiting && showNext()) parts.push(t('coordinatorProgress.sidebar.waiting', { count: tally.waiting }));
  if (tally.pending && showNext()) parts.push(t('coordinatorProgress.sidebar.pending', { count: tally.pending }));
  if (tally.limited && showNext()) parts.push(t('coordinatorProgress.limitsHeading', { count: tally.limited }));
  return parts.length ? parts.join(' · ') : t('coordinatorProgress.sidebar.allDone');
}

/** A board text as shown: its display translation when the board carries one. */
export function coordinatorProgressText(translation: CoordinatorProgressTranslation | undefined, text: string): string {
  return translation?.texts.find(entry => entry.source === text)?.text ?? text;
}
