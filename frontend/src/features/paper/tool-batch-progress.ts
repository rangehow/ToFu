/** Shared Paper tool-occurrence matching and batch receipt projection.
 *
 * A Paper adapter emits one `tool_progress` frame per settled ORIGINAL
 * search/fetch occurrence. These helpers fold those frames into the existing
 * tool row that start/done already own; they are a consumer of the declared
 * task-event fields, not a new wire format. Item labels and provider detail
 * never enter the row.
 */
import type { PaperPushEvent } from './push-transport';

export interface PaperToolOccurrence {
  roundNum?: unknown;
  toolCallId?: unknown;
  status?: string;
  _paperInsight?: boolean;
  _batchTotal?: number;
  _batchDone?: number;
  _batchFailed?: number;
  _batchFailureLowerBound?: boolean;
  _batchFailedOrdinals?: string;
}

/** Match one actual occurrence, never a label or a recycled ordinal alone.
 *
 * A present call ID must match exactly. Only legacy ordinary events without a
 * call ID may use an unambiguous round number; insight runs have their own
 * recycled round space and therefore always require their call identity.
 */
export function findPaperToolOccurrence<T extends PaperToolOccurrence>(
  rounds: readonly T[], event: PaperPushEvent,
): T | undefined {
  const insight = event.insight === true;
  const call = event.toolCallId;
  if (call != null && typeof call !== 'string') return undefined;
  const hasCall = typeof call === 'string' && call.trim().length > 0;
  if (typeof call === 'string' && call.length > 0 && !hasCall) return undefined;
  const number = event.roundNum;
  const hasNumber = typeof number === 'number' && Number.isSafeInteger(number);
  if ((!hasCall && insight) || (!hasCall && !hasNumber)) return undefined;
  if (number != null && !hasNumber) return undefined;
  const matches = rounds.filter(round =>
    (round._paperInsight === true) === insight
    && (!hasCall || round.toolCallId === call)
    && (!hasNumber || round.roundNum === number));
  return matches.length === 1 ? matches[0] : undefined;
}

/** Detect the batch fields without treating a legacy output chunk as a receipt. */
export function isPaperBatchProgress(event: PaperPushEvent): boolean {
  return event.batchTotal != null || event.batchDone != null
    || event.batchItem != null || event.batchOk != null;
}

/** Fold one item receipt into a live occurrence. Returns whether anything changed.
 *
 * `batchDone` is the producer's unique completion ordinal, so a replay that
 * begins mid-batch (or arrives out of order) still shows the CURRENT count;
 * the row never rewinds. Only observed unsuccessful ordinals are retained,
 * and their distinct count is reported as a lower bound because push/replay
 * can omit an earlier frame.
 */
export function applyPaperBatchProgress(
  round: PaperToolOccurrence, event: PaperPushEvent,
): boolean {
  const total = event.batchTotal;
  const ordinal = event.batchDone;
  if (round.status !== 'searching'
      || typeof total !== 'number' || !Number.isSafeInteger(total) || total < 1
      || typeof ordinal !== 'number' || !Number.isSafeInteger(ordinal)
      || ordinal < 1 || ordinal > total
      || (round._batchTotal != null && round._batchTotal !== total)) return false;

  const oldDone = round._batchDone ?? 0;
  const oldFailed = round._batchFailed ?? 0;
  const oldTotal = round._batchTotal;
  round._batchTotal = total;
  round._batchFailureLowerBound = true;
  round._batchDone = Math.max(oldDone, ordinal);
  if (event.batchOk === false) {
    let failed: unknown = [];
    try { failed = JSON.parse(round._batchFailedOrdinals || '[]'); } catch { /* no prior receipt */ }
    const ordinals = new Set<number>(Array.isArray(failed)
      ? failed.filter((value): value is number =>
        typeof value === 'number' && Number.isSafeInteger(value) && value >= 1 && value <= total)
      : []);
    ordinals.add(ordinal);
    round._batchFailedOrdinals = JSON.stringify([...ordinals].sort((a, b) => a - b));
    round._batchFailed = Math.max(oldFailed, ordinals.size);
  }
  return oldTotal !== total || oldDone !== round._batchDone
    || oldFailed !== (round._batchFailed ?? 0);
}

/** Drop transient receipt identities when the occurrence settles; the final
 * counters remain available to the row's terminal presentation. */
export function finishPaperBatchProgress(round: PaperToolOccurrence): void {
  delete round._batchFailedOrdinals;
}

/** Terminal tool settlement preserves the producer's rejection verdict. */
export function settlePaperToolRound(
  round: PaperToolOccurrence, event: PaperPushEvent,
): void {
  round.status = event.status === 'rejected' ? 'rejected' : 'done';
  finishPaperBatchProgress(round);
}
