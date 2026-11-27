/** Live and rehydrated batch counters reach the existing occurrence-matched tool card. */
import { expect, it } from 'vitest';
import type { TurnRecord } from '../../../api/conversation-sync.generated';
import { sameBlock } from '../../ui/surface-presentation-equality';
import { selectTurnBlocks } from './turn-blocks';

function turn(done: number, failed: number): TurnRecord {
  return {
    turnId: 'turn', conversationId: 'conv', actor: 'assistant', status: 'running',
    laneId: 'main', projectionRevision: done,
    projection: {
      content: '',
      segments: [{ type: 'tool_use', blockId: 'tool:call', id: 'call', name: 'web_search',
        roundNum: 1, attemptId: 'attempt', taskId: 'task', input: {} }],
      toolRounds: [{ roundNum: 1, toolCallId: 'call', toolName: 'web_search',
        attemptId: 'attempt', taskId: 'task', status: 'searching',
        _batchTotal: 3, _batchDone: done, _batchFailed: failed }],
    },
  } as unknown as TurnRecord;
}

it('repaints the same running occurrence on progress and reuses an equal rehydrated snapshot', () => {
  const first = selectTurnBlocks(turn(1, 0)).find(block => block.kind === 'tool')!;
  const second = selectTurnBlocks(turn(3, 2)).find(block => block.kind === 'tool')!;
  const reloaded = selectTurnBlocks(turn(3, 2)).find(block => block.kind === 'tool')!;
  expect(first.kind === 'tool' && first.round).toMatchObject({
    status: 'searching', _batchDone: 1, _batchTotal: 3,
  });
  expect(second.kind === 'tool' && second.round).toMatchObject({
    status: 'searching', _batchDone: 3, _batchTotal: 3, _batchFailed: 2,
  });
  expect(sameBlock(first, second)).toBe(false);
  expect(sameBlock(second, reloaded)).toBe(true);
});
