// @vitest-environment jsdom
/** Paper Q&A folds batch receipts into the same tool rows it renders. */
import { describe, expect, it } from 'vitest';
import { applyQAEvent } from './qa';

function assistant() {
  return {
    role: 'assistant' as const,
    content: '',
    status: 'running' as const,
    toolRounds: [] as Array<Record<string, unknown>>,
    _seqSeen: -1,
  };
}

describe('Q&A batch progress', () => {
  it('advances per completed occurrence, counts a failure and settles the row', () => {
    const message = assistant();
    applyQAEvent(message, {
      type: 'tool_start', roundNum: 1, toolCallId: 'qa-1', toolName: 'web_search',
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 1, batchOk: true,
      batchItem: 'item 1', detail: '1/2 · item 1 · ok',
    });
    expect(message.toolRounds[0]).toMatchObject({
      _batchTotal: 2, _batchDone: 1, _batchFailureLowerBound: true,
    });
    expect(message.toolRounds[0]).not.toHaveProperty('detail');
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 2, batchOk: false,
    });
    expect(message.toolRounds[0]).toMatchObject({ _batchDone: 2, _batchFailed: 1 });
    applyQAEvent(message, { type: 'tool_done', roundNum: 1, toolCallId: 'qa-1' });
    expect(message.toolRounds[0]).toMatchObject({ status: 'done', _batchDone: 2 });
    expect(applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 2, batchDone: 2, batchOk: false,
    })).toBe(false);
  });

  it('keeps the current count when reconnect replays an older ordinal', () => {
    const message = assistant();
    applyQAEvent(message, {
      type: 'tool_start', roundNum: 1, toolCallId: 'qa-1', toolName: 'web_search',
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 8, batchDone: 5, batchOk: true,
    });
    applyQAEvent(message, {
      type: 'tool_progress', roundNum: 1, toolCallId: 'qa-1',
      batchTotal: 8, batchDone: 2, batchOk: true,
    });
    expect(message.toolRounds[0]).toMatchObject({ _batchDone: 5, _batchTotal: 8 });
  });
});
