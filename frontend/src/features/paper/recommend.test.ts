// @vitest-environment jsdom
/** Paper recommendation stream folds batch receipts into its live tool rows. */
import { describe, expect, it } from 'vitest';
import { applyRecommendEvent, newRecStream } from './recommend';

function running() {
  const stream = newRecStream('synthetic request');
  stream.status = 'running';
  return stream;
}

describe('recommend batch progress', () => {
  it('advances the live counter per completed occurrence and counts a failure', () => {
    const stream = running();
    expect(applyRecommendEvent(stream, {
      type: 'tool_start', roundNum: 1, toolCallId: 'rec-1', toolName: 'web_search',
    })).toBe(true);
    expect(applyRecommendEvent(stream, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 3, batchDone: 1, batchOk: true,
      batchItem: 'item 1', detail: '1/3 · item 1 · ok',
    })).toBe(true);
    expect(stream.toolRounds[0]).toMatchObject({
      _batchTotal: 3, _batchDone: 1, _batchFailureLowerBound: true,
    });
    expect(stream.toolRounds[0]).not.toHaveProperty('detail');
    expect(applyRecommendEvent(stream, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 3, batchDone: 2, batchOk: false,
    })).toBe(true);
    expect(stream.toolRounds[0]).toMatchObject({
      _batchDone: 2, _batchFailed: 1, _batchFailureLowerBound: true,
    });
  });

  it('settles on tool_done and fences late progress', () => {
    const stream = running();
    applyRecommendEvent(stream, {
      type: 'tool_start', roundNum: 1, toolCallId: 'rec-1', toolName: 'web_search',
    });
    applyRecommendEvent(stream, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 2, batchDone: 2, batchOk: true,
    });
    expect(applyRecommendEvent(stream, {
      type: 'tool_done', roundNum: 1, toolCallId: 'rec-1',
    })).toBe(true);
    expect(stream.toolRounds[0]).toMatchObject({ status: 'done', _batchDone: 2 });
    expect(applyRecommendEvent(stream, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 2, batchDone: 2, batchOk: false,
    })).toBe(false);
    expect(stream.toolRounds[0]._batchFailed).toBeUndefined();
    stream.status = 'done';
    expect(applyRecommendEvent(stream, {
      type: 'tool_start', roundNum: 2, toolCallId: 'late', toolName: 'web_search',
    })).toBe(false);
    expect(stream.toolRounds).toHaveLength(1);
  });

  it('shows the current ordinal when a reconnect replays a mid-batch window', () => {
    const stream = running();
    applyRecommendEvent(stream, {
      type: 'tool_start', seq: 4, roundNum: 1, toolCallId: 'rec-1', toolName: 'web_search',
    });
    applyRecommendEvent(stream, {
      type: 'tool_progress', seq: 9, roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 10, batchDone: 7, batchOk: true,
    });
    expect(stream.toolRounds[0]).toMatchObject({ _batchDone: 7, _batchTotal: 10 });
    applyRecommendEvent(stream, {
      type: 'tool_progress', seq: 6, roundNum: 1, toolCallId: 'rec-1',
      batchTotal: 10, batchDone: 3, batchOk: true,
    });
    expect(stream.toolRounds[0]._batchDone).toBe(7);
  });
});
