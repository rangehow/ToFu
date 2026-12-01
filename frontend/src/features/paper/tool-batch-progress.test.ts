/** Exact Paper tool-occurrence identity and honest batch receipts. */
import { describe, expect, it } from 'vitest';
import {
  applyPaperBatchProgress, findPaperToolOccurrence, finishPaperBatchProgress,
  isPaperBatchProgress, settlePaperToolRound,
} from './tool-batch-progress';

type Row = {
  roundNum?: number; toolCallId?: string; status?: string;
  _paperInsight?: boolean; _batchTotal?: number; _batchDone?: number;
  _batchFailed?: number; _batchFailureLowerBound?: boolean;
  _batchFailedOrdinals?: string;
};

describe('Paper tool occurrence identity', () => {
  it('never guesses an insight occurrence by round or an empty ID', () => {
    const rounds: Row[] = [{ roundNum: 1, toolCallId: 'insight-1', _paperInsight: true }];
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', insight: true, roundNum: 1,
    })).toBeUndefined();
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', insight: true, roundNum: 1, toolCallId: '',
    })).toBeUndefined();
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', insight: true, roundNum: 1, toolCallId: 'wrong',
    })).toBeUndefined();
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', insight: true, roundNum: 1, toolCallId: 'insight-1',
    })).toBe(rounds[0]);
  });

  it('keeps the legacy ordinary round path but rejects ambiguous or foreign rows', () => {
    const rounds: Row[] = [
      { roundNum: 1, toolCallId: '', status: 'searching' },
      { roundNum: 2, toolCallId: 'main-2', status: 'searching' },
    ];
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', roundNum: 1,
    })).toBe(rounds[0]);
    expect(findPaperToolOccurrence(rounds, {
      type: 'tool_progress', roundNum: 2, toolCallId: 'other',
    })).toBeUndefined();
    expect(findPaperToolOccurrence([
      ...rounds,
      { roundNum: 2, toolCallId: 'main-2', status: 'searching' },
    ], { type: 'tool_progress', roundNum: 2, toolCallId: 'main-2' })).toBeUndefined();
    expect(findPaperToolOccurrence([
      { roundNum: 1, toolCallId: 'main', status: 'searching' },
      { roundNum: 1, toolCallId: 'insight', _paperInsight: true, status: 'searching' },
    ], { type: 'tool_progress', roundNum: 1, toolCallId: 'main' })).toEqual({
      roundNum: 1, toolCallId: 'main', status: 'searching',
    });
  });
});

describe('Paper batch receipts', () => {
  it('recognises only the versioned batch fields', () => {
    expect(isPaperBatchProgress({ type: 'tool_progress', chunk: 'stdout' })).toBe(false);
    expect(isPaperBatchProgress({ type: 'tool_progress', batchTotal: 2 })).toBe(true);
    expect(isPaperBatchProgress({ type: 'tool_progress', batchOk: false })).toBe(true);
  });

  it('counts unique completed receipts and never copies the label or detail', () => {
    const row: Row = { status: 'searching', toolCallId: 'call-1', roundNum: 1 };
    expect(applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 3, batchDone: 1,
      batchItem: 'item 1', detail: '1/3 · item 1 · ok', batchOk: true,
    })).toBe(true);
    expect(row).toMatchObject({
      _batchTotal: 3, _batchDone: 1, _batchFailureLowerBound: true,
    });
    expect(row).not.toHaveProperty('detail');
    expect(row).not.toHaveProperty('batchItem');
    expect(applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 3, batchDone: 1,
      batchOk: false,
    })).toBe(true);
    expect(row._batchFailed).toBe(1);
    expect(row._batchFailedOrdinals).toBe('[1]');
    // A replayed completion ordinal is not a second failure.
    applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 3, batchDone: 1, batchOk: false,
    });
    expect(row._batchFailed).toBe(1);
    expect(applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 3, batchDone: 3, batchOk: false,
    })).toBe(true);
    expect(row._batchDone).toBe(3);
    expect(row._batchFailed).toBe(2);
    expect(applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 3, batchDone: 4,
    })).toBe(false);
    expect(applyPaperBatchProgress(row, {
      type: 'tool_progress', batchTotal: 4, batchDone: 4,
    })).toBe(false);
    expect(applyPaperBatchProgress({ ...row, status: 'done' }, {
      type: 'tool_progress', batchTotal: 3, batchDone: 2,
    })).toBe(false);
  });

  it('drops transient receipt state when the occurrence settles', () => {
    const row: Row = { status: 'searching', _batchTotal: 2, _batchDone: 2,
      _batchFailed: 1, _batchFailedOrdinals: '[2]', _batchFailureLowerBound: true };
    finishPaperBatchProgress(row);
    expect(row._batchFailedOrdinals).toBeUndefined();
    expect(row).toMatchObject({ _batchTotal: 2, _batchDone: 2, _batchFailed: 1 });
  });

  it('settles a tool row as rejected rather than a false success', () => {
    const row: Row = { status: 'searching', _batchFailedOrdinals: '[1]' };
    settlePaperToolRound(row, { type: 'tool_done', status: 'rejected' });
    expect(row.status).toBe('rejected');
    expect(row._batchFailedOrdinals).toBeUndefined();
    const ok: Row = { status: 'searching' };
    settlePaperToolRound(ok, { type: 'tool_done' });
    expect(ok.status).toBe('done');
  });
});
