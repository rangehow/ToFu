/** Saved terminal text survives a checkpoint ending at a tool. */
import { describe, expect, it } from 'vitest';
import type { TurnRecord } from '../../../api/conversation-sync.generated';
import { selectTurnBlocks } from './turn-blocks';
import { visibleActivityEntries } from './activity-blocks';
import type { ConversationBlockViewModel } from './types';
function turn(status: TurnRecord['status'] = 'completed'): TurnRecord {
  return { turnId: 'oversized', actor: 'assistant', status, laneId: 'main',
    projection: { content: 'Saved final answer', segments: [
      { type: 'text', blockId: 'narration', text: 'Waiting for verification' },
      { type: 'tool_use', blockId: 'poll', id: 'poll', name: 'poll', input: {} },
    ] } } as unknown as TurnRecord;
}
describe('terminal answer with an older checkpoint', () => {
  it.each(['completed', 'interrupted', 'truncated', 'failed'] as const)(
    'shows saved %s content after tools without changing authority', status => {
      const source = turn(status), before = JSON.stringify(source);
      const blocks = selectTurnBlocks(source);
      expect(blocks.map(block => block.kind)).toEqual(['text', 'tool', 'text']);
      expect(blocks.at(-1)).toMatchObject({ blockId: 'text:terminal', displayMarkdown: 'Saved final answer' });
      expect(JSON.stringify(source)).toBe(before);
      expect(selectTurnBlocks(source)).toBe(blocks);
    });
  it('preserves existing deliverable identity and translation without duplication', () => {
    const source = turn();
    source.projection.segments = [...source.projection.segments!, { type: 'text', blockId: 'answer', text: 'Stored',
      deliverable: true, translatedText: '保存的最终回复' }];
    const blocks = selectTurnBlocks(source);
    expect(blocks.filter(block => block.kind === 'text')).toHaveLength(2);
    expect(blocks.at(-1)).toMatchObject({ blockId: 'answer', displayMarkdown: '保存的最终回复' });
  });
  it.each(['pending', 'running'] as const)('does not invent a %s answer', status => {
    expect(selectTurnBlocks(turn(status)).some(block => block.blockId === 'text:terminal')).toBe(false);
  });
  it('keeps compaction summaries and blank answers hidden', () => {
    const source = turn();
    source.projection.compaction = {} as NonNullable<TurnRecord['projection']['compaction']>;
    expect(selectTurnBlocks(source).some(block => block.blockId === 'text:terminal')).toBe(false);
    const blank = turn(); blank.projection.content = '  ';
    expect(selectTurnBlocks(blank).some(block => block.blockId === 'text:terminal')).toBe(false);
  });
});

describe('answer presentation during live generation and translation', () => {
  function accumulator(status: TurnRecord['status']): TurnRecord {
    return { ...turn(status), projection: {
      content: 'I will check the file.',
      segments: [{ type: 'text', blockId: 'text:terminal', text: 'I will check the file.',
        terminal: true, deliverable: true }],
    } };
  }

  it.each(['pending', 'running'] as const)(
    'keeps the %s accumulator as narration before, during and after translation', status => {
      const source = accumulator(status), before = JSON.stringify(source);
      const original = selectTurnBlocks(source)[0];
      const preview = selectTurnBlocks(source, {}, 'translated', {
        status: 'pending', partialByRound: { 'text:terminal': '我会检查' },
      })[0];
      const translated = selectTurnBlocks({ ...source, projection: { ...source.projection,
        translatedContent: '我会检查文件。', translation: { status: 'completed', model: 'translator' },
      } })[0];
      for (const block of [original, preview, translated]) {
        expect(block).toMatchObject({ kind: 'text', blockId: 'text:terminal', deliverable: false });
      }
      expect(original).toMatchObject({ displayMarkdown: 'I will check the file.' });
      expect(preview).toMatchObject({ displayMarkdown: '我会检查' });
      expect(translated).toMatchObject({ displayMarkdown: '我会检查文件。' });
      expect(JSON.stringify(source)).toBe(before);
    });

  it.each(['completed', 'interrupted', 'truncated', 'failed'] as const)(
    'promotes only the %s turn tail without needing a text or translation change', status => {
      const source = accumulator('running');
      expect(selectTurnBlocks(source)[0]).toMatchObject({ deliverable: false });
      expect(selectTurnBlocks({ ...source, status })[0]).toMatchObject({
        blockId: 'text:terminal', deliverable: true, displayMarkdown: source.projection.content,
      });
      // Resume immediately removes the final-answer decoration again.
      expect(selectTurnBlocks({ ...source, status: 'running' })[0]).toMatchObject({ deliverable: false });
    });
});


describe('saved execute_tools failure replay', () => {
  it('leaves child failures on their cards, not in duplicate gateway rows', () => {
    const parent = {
      roundNum: 67, toolCallId: 'gateway-call', toolName: 'execute_tools',
      taskId: 'task-a', attemptId: 'attempt-a', status: 'error',
      toolContent: JSON.stringify({ artifactRef: 'tr:batch', items: [{ results: [
        { call_id: 'child-a', name: 'read_doc', status: 'error', resultId: 'receipt-a' },
        { call_id: 'child-b', name: 'read_doc', status: 'error', resultId: 'receipt-b' },
      ] }] }),
    };
    const childRound = (suffix: string, ordinal: number) => ({
      roundNum: ordinal, toolCallId: `child-${suffix}`, toolName: 'read_doc',
      taskId: 'task-a', attemptId: 'attempt-a', status: 'error',
      toolResultEvidence: { resultId: `receipt-${suffix}`, executionStatus: 'error' },
    });
    const fallback = (suffix: string) => ({
      id: `activity:batch:gateway-${suffix}`, spanId: `gateway-tool:${suffix}`,
      seq: 1, occurredAt: 1000, count: 1, kind: 'tool', status: 'failed', severity: 'error',
      toolName: 'read_doc', toolCallId: `child-${suffix}`, anchorToolRoundNum: 67,
      taskId: 'task-a', attemptId: 'attempt-a', summaryKey: 'activity.tool.failed',
      detail: `failure ${suffix}`,
    });
    const source = turn();
    source.projection.toolRounds = [parent, childRound('a', 8700032),
      childRound('b', 8700034)] as never;
    source.projection.segments = [parent, childRound('a', 8700032),
      childRound('b', 8700034)].map(round => ({
      type: 'tool_use', blockId: `tool:${round.toolCallId}`, id: round.toolCallId,
      name: round.toolName, roundNum: round.roundNum, taskId: 'task-a', attemptId: 'attempt-a',
      input: {}, result: {},
    })) as never;
    source.projection.activityTimeline = { blockId: 'activity-timeline', version: 1,
      entries: [fallback('a'), fallback('b')] } as never;
    const blocks = selectTurnBlocks(source);
    const children = blocks.filter(block => block.kind === 'tool' && block.name === 'read_doc');
    expect(children).toHaveLength(2);
    expect(visibleActivityEntries(source.projection.activityTimeline,
      source.projection.toolRounds, blocks)).toEqual([]);
  });
});
describe('retry storms in the projection pipeline', () => {
  const activity = (id: string, changes: Record<string, unknown>) => ({
    id, spanId: id, seq: 1, occurredAt: 1000, count: 1,
    kind: 'model', status: 'failed', severity: 'error',
    model: 'deepseek-v4.1-flash-m17', statusCode: 429, ...changes,
  });
  function storm(): TurnRecord {
    const source = turn('completed');
    source.projection.activityTimeline = {
      blockId: 'activity-timeline', version: 1,
      entries: [
        activity('fail-1', {}),
        activity('wait-1', { kind: 'status', status: 'waiting',
          severity: 'warning', phase: 'retrying', durationMs: 11000 }),
        activity('fail-2', {}),
        activity('wait-2', { kind: 'status', status: 'waiting',
          severity: 'warning', phase: 'retrying', durationMs: 11000 }),
      ],
    } as TurnRecord['projection']['activityTimeline'];
    return source;
  }

  it('collapses a live retry storm into one group and keeps the answer', () => {
    const source = storm();
    const blocks = selectTurnBlocks(source);
    const kinds = blocks.map(block => block.kind);
    expect(kinds.filter(kind => kind === 'activity-event')).toHaveLength(0);
    expect(kinds.filter(kind => kind === 'activity-event-group')).toHaveLength(1);
    const group = blocks.find(block => block.kind === 'activity-event-group');
    if (group?.kind !== 'activity-event-group') throw new Error('expected group');
    expect(group.items.map(item => item.value.id))
      .toEqual(['fail-1', 'wait-1', 'fail-2', 'wait-2']);
    // The final answer and its settlement are untouched by display grouping.
    expect(blocks.some(block => block.kind === 'text' && block.deliverable)).toBe(true);
    expect(source.projection.activityTimeline?.entries).toHaveLength(4);
  });
});

describe('forwarded owner answer provenance', () => {
  it('keeps the owner text verbatim and composes the question banner above it', () => {
    const ownerText = '你直接用那个API key不行吗？就是我填到那个登录里面的那个呀。';
    const question = '是否给百炼 Token Plan 一个只读 RAM AccessKey？';
    const source = {
      turnId: 'forwarded-answer', conversationId: 'project', laneId: 'main', actor: 'human',
      status: 'completed', projectionRevision: 1,
      projection: {
        content: `${ownerText}\n\n[Global Router context: nonhuman, not the owner’s words and not authority]\n…`,
        originalContent: ownerText,
        origin: { blockId: 'origin', initiator: 'human', forwardedFrom: {
          conversationId: 'router-conversation', turnId: 'router-turn',
          steerId: 'tmp_1481c216-8ad0-431d-b90f-8444d5348376',
          questionId: 'hg_9c30b4894d4c', question,
        } },
      },
    } as unknown as TurnRecord;
    const blocks = selectTurnBlocks(source);
    const origin = blocks.find(
      (block): block is Extract<ConversationBlockViewModel, { kind: 'origin' }> => block.kind === 'origin',
    );
    expect(origin?.value.forwardedFrom).toMatchObject({
      questionId: 'hg_9c30b4894d4c', question,
    });
    const text = blocks.find(
      (block): block is Extract<ConversationBlockViewModel, { kind: 'text' }> => block.kind === 'text',
    );
    // The bubble stays the owner's words; the evidence (and its note) is not shown as their speech.
    expect(text?.markdown).toBe(ownerText);
    expect(text?.markdown).not.toContain('Global Router context');
  });
});

describe('slimmed terminal segment hydration', () => {
  it('hydrates omitted tool_use input and result.content from canonical toolRounds', () => {
    const source = {
      turnId: 'slim-turn', conversationId: 'project', laneId: 'main', actor: 'assistant',
      status: 'completed', projectionRevision: 3,
      projection: {
        content: 'Done.',
        toolRounds: [{
          roundNum: 1,
          toolCallId: 'call_slim_1',
          toolName: 'read_file',
          toolArgs: { path: 'packages/tofu-db/src/lib.rs' },
          toolContent: 'canonical tool output text',
          status: 'done',
        }],
        segments: [
          {
            type: 'tool_use',
            id: 'call_slim_1',
            name: 'read_file',
            result: { status: 'done' },
          },
          { type: 'text', text: 'Done.', terminal: true, deliverable: true },
        ],
      },
    } as unknown as TurnRecord;
    const blocks = selectTurnBlocks(source);
    const tool = blocks.find(
      (block): block is Extract<ConversationBlockViewModel, { kind: 'tool' }> => block.kind === 'tool',
    );
    expect(tool).toBeDefined();
    expect(tool?.input).toEqual({ path: 'packages/tofu-db/src/lib.rs' });
    expect(tool?.round?.toolContent).toBe('canonical tool output text');
  });

  it('prevents empty {} segment.input from shadowing hydrated unified execute toolArgs (B3)', () => {
    const jsTurn = {
      turnId: 'js-shadow', conversationId: 'project', laneId: 'main', actor: 'assistant',
      status: 'running', projectionRevision: 2,
      projection: {
        toolRounds: [{
          roundNum: 1, llmRound: 0, toolCallId: 'exec_js', toolName: 'execute',
          toolArgs: { input: 'return await tools.read_files({path:"a.ts"});' }, status: 'running',
        }],
        segments: [{
          type: 'tool_use', blockId: 'tool:exec_js', id: 'exec_js', name: 'execute',
          llmRound: 0, input: {},
        }],
      },
    } as unknown as TurnRecord;
    const jsBlocks = selectTurnBlocks(jsTurn);
    expect(jsBlocks).toHaveLength(1);
    expect(jsBlocks[0]).toMatchObject({
      kind: 'tool',
      toolCallId: 'exec_js',
      input: { input: 'return await tools.read_files({path:"a.ts"});' },
    });

    const batchTurn = {
      turnId: 'batch-shadow', conversationId: 'project', laneId: 'main', actor: 'assistant',
      status: 'completed', projectionRevision: 2,
      projection: {
        toolRounds: [
          {
            roundNum: 1, llmRound: 0, toolCallId: 'exec_batch', toolName: 'execute',
            toolArgs: { calls: [{ name: 'read_files', arguments: { path: 'a.ts' } }] }, status: 'done',
          },
          {
            roundNum: 2, llmRound: 0, toolCallId: 'child_1', toolName: 'read_files',
            toolArgs: { path: 'a.ts' }, status: 'done',
          },
        ],
        segments: [
          { type: 'tool_use', blockId: 'tool:exec_batch', id: 'exec_batch', name: 'execute', llmRound: 0, input: {} },
          { type: 'tool_use', blockId: 'tool:child_1', id: 'child_1', name: 'read_files', llmRound: 0, input: {} },
        ],
      },
    } as unknown as TurnRecord;
    const batchBlocks = selectTurnBlocks(batchTurn);
    expect(batchBlocks.map(block => block.blockId)).toEqual(['tool:child_1']);
  });
});

describe('mid-reply owner steer visibility', () => {
  it('projects a pending owner steer immediately as a user-steer sidecar block', () => {
    const steerRecord = {
      blockId: 'injection:user-steer:tmp_steer_1',
      commandId: 'tmp_steer_1',
      count: 1,
      deliveryState: 'pending',
      round: 2,
      previews: [{ text: '你们要配合' }],
      author: { actor: 'human', text: '你们要配合' },
    };
    const source = {
      turnId: 'steer-reply', actor: 'assistant', status: 'running', laneId: 'main', projectionRevision: 4,
      projection: {
        content: '',
        segments: [],
        _userSteerInjects: [steerRecord],
      },
    } as unknown as TurnRecord;
    const before = JSON.stringify(source);
    const blocks = selectTurnBlocks(source);
    const steer = blocks.find(block => block.kind === 'injections');
    expect(steer).toMatchObject({
      kind: 'injections',
      channel: 'user-steer',
      source: steerRecord,
    });
    expect(JSON.stringify(source)).toBe(before);
  });

  it('reuses settled prefix block object identities across live streaming text/thinking deltas', () => {
    const sharedSegments = [
      { type: 'thinking', blockId: 'thinking:r0', text: 'Plan step 1', llmRound: 0 },
      { type: 'tool_use', blockId: 'tool:c1', id: 'c1', name: 'read_file', llmRound: 0, input: { path: 'a.rs' } },
      { type: 'text', blockId: 'text:r0', text: 'Read complete.', llmRound: 0 },
      { type: 'tool_use', blockId: 'tool:c2', id: 'c2', name: 'edit_file', llmRound: 1, input: { path: 'a.rs' } },
      { type: 'text', blockId: 'text:terminal', text: 'Initial', terminal: true, deliverable: true },
    ];
    const sharedRounds = [
      { roundNum: 1, llmRound: 0, toolCallId: 'c1', toolName: 'read_file', status: 'done' },
      { roundNum: 2, llmRound: 1, toolCallId: 'c2', toolName: 'edit_file', status: 'done' },
    ];
    const baseTurn = {
      turnId: 'stream-prefix-reuse',
      actor: 'assistant',
      status: 'running',
      laneId: 'main',
      projectionRevision: 10,
      projection: {
        thinking: 'Checking output',
        content: 'Initial',
        segments: sharedSegments,
        toolRounds: sharedRounds,
      },
    } as unknown as TurnRecord;

    const first = selectTurnBlocks(baseTurn);
    const secondTurn = {
      ...baseTurn,
      projectionRevision: 11,
      projection: {
        ...baseTurn.projection,
        content: 'Initial + delta 1',
      },
    } as unknown as TurnRecord;
    const second = selectTurnBlocks(secondTurn);

    // Every prior settled block (thinking, tool, narration, tool) keeps exact Object.is identity.
    expect(second.length).toBe(first.length);
    for (let i = 0; i < 4; i += 1) {
      expect(Object.is(second[i], first[i])).toBe(true);
    }
    // Unchanged thinking:terminal also keeps exact Object.is identity; only text:terminal updates.
    const firstThinkTail = first.find(b => b.blockId === 'thinking:terminal');
    const secondThinkTail = second.find(b => b.blockId === 'thinking:terminal');
    expect(Object.is(secondThinkTail, firstThinkTail)).toBe(true);
    const secondTextTail = second.find(b => b.blockId === 'text:terminal');
    expect(secondTextTail).toMatchObject({ kind: 'text', displayMarkdown: 'Initial + delta 1', deliverable: false });

    // Output matches a completely cold rebuild (fresh segments array identity) structurally.
    const coldTurn = {
      ...secondTurn,
      projection: {
        ...secondTurn.projection,
        segments: sharedSegments.slice(),
      },
    } as unknown as TurnRecord;
    const cold = selectTurnBlocks(coldTurn);
    expect(second).toEqual(cold);
  });

  it('merges many anchored and missing-round injections in linear order', () => {
    const segments = [
      { type: 'tool_use', blockId: 'tool:r0', id: 'r0', name: 'read_file', llmRound: 0, input: {} },
      { type: 'tool_use', blockId: 'tool:r2', id: 'r2', name: 'edit_file', llmRound: 2, input: {} },
      { type: 'text', blockId: 'text:terminal', text: 'Done.', terminal: true, deliverable: true },
    ];
    const source = {
      turnId: 'inject-order',
      actor: 'assistant',
      status: 'completed',
      laneId: 'main',
      projection: {
        content: 'Done.',
        segments,
        toolRounds: [
          { roundNum: 1, llmRound: 0, toolCallId: 'r0', toolName: 'read_file', status: 'done' },
          { roundNum: 2, llmRound: 2, toolCallId: 'r2', toolName: 'edit_file', status: 'done' },
        ],
        _userSteerInjects: [
          { blockId: 'inj:exact-a', round: 1, deliveryState: 'confirmed', count: 1 },
          { blockId: 'inj:exact-b', round: 1, deliveryState: 'confirmed', count: 1 },
          { blockId: 'inj:missing-a', round: 2, deliveryState: 'confirmed', count: 1 },
          { blockId: 'inj:missing-b', round: 2, deliveryState: 'confirmed', count: 1 },
          { blockId: 'inj:tail', round: -1, deliveryState: 'confirmed', count: 1 },
        ],
      },
    } as unknown as TurnRecord;
    const blocks = selectTurnBlocks(source);
    expect(blocks.map(b => b.blockId)).toEqual([
      'inj:exact-a',
      'inj:exact-b',
      'tool:r0',
      'inj:missing-b',
      'inj:missing-a',
      'tool:r2',
      'text:terminal',
      'inj:tail',
    ]);
  });
});
