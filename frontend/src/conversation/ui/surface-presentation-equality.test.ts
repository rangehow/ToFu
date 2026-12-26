/** Executable repaint contracts: semantic replay, visible changes and bounded work. */
import { describe, expect, it } from 'vitest';
import type {
  ConversationQueueItemViewModel,
  ConversationTurnViewModel,
} from '../presentation/conversation-view-model';
import {
  createBlockTurnContext, sameBlock, samePresentationValue, sameQueueItem, sameTurnFooter,
} from './surface-presentation-equality';
import type {
  ProgramBlockViewModel,
  TextBlockViewModel,
  ThinkingBlockViewModel,
  ToolBlockViewModel,
} from '../presentation/view-model/types';

describe('presentation repaint decisions', () => {
  it('preserves equal snapshot values across object identity and key order', () => {
    expect(samePresentationValue(
      { command: 'build', receipt: { state: 'queued', revisions: [1, 2] } },
      { receipt: { revisions: [1, 2], state: 'queued' }, command: 'build' },
    )).toBe(true);
  });

  it('repaints changed leaves, missing fields and non-contract values', () => {
    expect(samePresentationValue({ exit: 0 }, { exit: 1 })).toBe(false);
    expect(samePresentationValue({ exit: undefined }, {})).toBe(false);
    expect(samePresentationValue(new Date(0), new Date(0))).toBe(false);
    expect(samePresentationValue([undefined], new Array(1))).toBe(false);
  });

  it('bounds shallow arrays before reading primitive leaves', () => {
    const previous = new Array(100_000).fill('same');
    const current = previous.slice();
    Object.defineProperty(previous, 0, { get() { throw new Error('unbounded read'); } });
    expect(samePresentationValue(previous, current)).toBe(false);
    expect(samePresentationValue(previous, previous)).toBe(true);
  });

  it('shares a visit budget across nested branches instead of resetting per branch', () => {
    const previous = Array.from({ length: 100 }, () => new Array(100).fill(0));
    expect(samePresentationValue(previous, structuredClone(previous))).toBe(false);
  });

  it('bounds deep and cyclic values by requesting a repaint', () => {
    const nested = () => {
      let value: unknown = 0;
      for (let index = 0; index < 100; index += 1) value = { value };
      return value;
    };
    const previous: Record<string, unknown> = {};
    const current: Record<string, unknown> = {};
    previous.self = previous;
    current.self = current;
    expect(samePresentationValue(nested(), nested())).toBe(false);
    expect(samePresentationValue(previous, current)).toBe(false);
  });

  it('keeps queued receipt nodes for semantic replay and repaints new evidence', () => {
    const item = (backgroundCommand: Record<string, unknown>) => ({
      queueId: 'queue-command', position: 1, kind: 'real', text: 'Build',
      source: { backgroundCommand },
    }) as unknown as ConversationQueueItemViewModel;
    const previous = item({ commandId: 'command', state: 'queued' });
    expect(sameQueueItem(previous, item({ state: 'queued', commandId: 'command' }))).toBe(true);
    expect(sameQueueItem(previous, item({ commandId: 'command', state: 'delivered' }))).toBe(false);
    const cyclic: Record<string, unknown> = {};
    cyclic.self = cyclic;
    expect(sameQueueItem(previous, item(cyclic))).toBe(false);
  });
});

it('repaints translation attribution changes but preserves unchanged text blocks', () => {
  const block: TextBlockViewModel = { kind: 'text', blockId: 'answer', source: {}, identitySource: 'contract',
    markdown: 'Body', displayMarkdown: 'Body', displayMode: 'original',
    terminal: true, deliverable: true, resumable: false, translationModel: 'gpt-6-luna' };
  expect(sameBlock(block, { ...block, source: {} })).toBe(true);
  expect(sameBlock(block, { ...block, translationModel: 'recorded-retry-model' })).toBe(false);
  expect(sameBlock(block, { ...block, translationModel: undefined })).toBe(false);
  expect(sameBlock(block, { ...block, inputTranslationCompleted: true })).toBe(false);
});

it('repaints the footer when a translation failure appears, changes cause or is withdrawn', () => {
  // Live translation activity changes no projection revision, so only the
  // failure fields themselves can request the repaint.
  const turn = (translation: Partial<ConversationTurnViewModel['metadata']['translation']>) => ({
    status: 'completed', commandPending: null, projectionRevision: 3, finish: null,
    metadata: { translation: { completed: false, available: false, displayMode: 'original',
      pending: false, failed: false, ...translation } },
  }) as unknown as ConversationTurnViewModel;
  const failed = turn({ failed: true, failureDetail: 'HTTP 429' });
  expect(sameTurnFooter(failed, turn({ failed: true, failureDetail: 'HTTP 429' }))).toBe(true);
  expect(sameTurnFooter(turn({}), failed)).toBe(false);
  expect(sameTurnFooter(failed, turn({ failed: true, failureDetail: 'HTTP 503' }))).toBe(false);
  expect(sameTurnFooter(failed, turn({ pending: true }))).toBe(false);
});

it('keeps settled reasoning when only its opaque provider signature differs', () => {
  // A live-settled Turn may still hold the signature that a completed
  // snapshot omits; it never renders, so it never forces a repaint.
  const thinking: ThinkingBlockViewModel = { kind: 'thinking', blockId: 'thinking:llm-0',
    identitySource: 'contract', source: { type: 'thinking', text: 'plan', signature: 'opaque' },
    markdown: 'plan', displayMarkdown: 'plan', displayMode: 'original', terminal: false,
    memberBlockIds: ['thinking:llm-0'] };
  expect(sameBlock(thinking, { ...thinking, source: { type: 'thinking', text: 'plan' } })).toBe(true);
  expect(sameBlock(thinking, { ...thinking, markdown: 'new plan' })).toBe(false);
});

it('tracks turn settlement, guidance resume options, swarm siblings and same-round counts for tool blocks (B5)', () => {
  const makeTurn = (
    status: ConversationTurnViewModel['status'],
    toolRounds: Record<string, unknown>[],
    resumeOptions?: Array<Record<string, unknown>>,
  ) => ({
    status,
    source: {
      projection: { toolRounds },
      settlement: resumeOptions ? { resumeOptions } : {},
    },
  }) as unknown as ConversationTurnViewModel;

  const execBlock = {
    kind: 'tool', blockId: 'tool:exec', identitySource: 'contract', source: { llmRound: 0 },
    toolCallId: 'exec', name: 'execute', input: { input: 'return 1;' }, result: {},
    round: { toolCallId: 'exec', toolName: 'execute', llmRound: 0, status: 'pending' },
  } as unknown as ToolBlockViewModel;
  const guidanceBlock = {
    kind: 'tool', blockId: 'tool:hg', identitySource: 'contract', source: { llmRound: 0 },
    toolCallId: 'hg', name: 'ask_human', input: {}, result: {},
    round: { toolCallId: 'hg', toolName: 'ask_human', llmRound: 0, guidanceId: 'g1', status: 'awaiting_human' },
  } as unknown as ToolBlockViewModel;
  const swarmBlock = {
    kind: 'tool', blockId: 'tool:sw', identitySource: 'contract', source: { llmRound: 0 },
    toolCallId: 'sw', name: 'spawn_agents', input: {}, result: {},
    round: { toolCallId: 'sw', toolName: 'spawn_agents', llmRound: 0, _swarm: true, status: 'done' },
  } as unknown as ToolBlockViewModel;
  const programBlock = {
    kind: 'program', blockId: 'program:p1', identitySource: 'contract', source: {},
    programCallId: 'p1', round: { _programSynthetic: true, programStatus: 'running' },
  } as unknown as ProgramBlockViewModel;
  const textBlock = {
    kind: 'text', blockId: 'text:terminal', identitySource: 'contract', source: {},
    markdown: 'hi', displayMarkdown: 'hi', displayMode: 'original',
    terminal: true, deliverable: false, resumable: false,
  } as unknown as TextBlockViewModel;
  const narrationBlock = {
    kind: 'text', blockId: 'text:narration:0', identitySource: 'contract', source: {},
    markdown: 'thinking aloud', displayMarkdown: 'thinking aloud', displayMode: 'original',
    terminal: false, deliverable: false, resumable: false,
  } as unknown as TextBlockViewModel;

  const runningTurn = makeTurn('running', [execBlock.round!, guidanceBlock.round!, swarmBlock.round!]);
  const settledTurn = makeTurn('interrupted', [execBlock.round!, guidanceBlock.round!, swarmBlock.round!], [
    { operation: 'answer_guidance', anchor: { guidanceId: 'g1' } },
  ]);
  const withdrawnTurn = makeTurn('interrupted', [execBlock.round!, guidanceBlock.round!, swarmBlock.round!], []);

  const runningCtx = createBlockTurnContext(runningTurn);
  const settledCtx = createBlockTurnContext(settledTurn);
  const withdrawnCtx = createBlockTurnContext(withdrawnTurn);

  // Settlement changes context for tool, program, and streaming terminal text
  // blocks (so hljs/KaTeX upgrade runs even for non-deliverable settled prose),
  // while leaving already-completed pre-tool narration blocks untouched.
  expect(runningCtx(execBlock)).not.toBe(settledCtx(execBlock));
  expect(runningCtx(programBlock)).not.toBe(settledCtx(programBlock));
  expect(runningCtx(textBlock)).not.toBe(settledCtx(textBlock));
  expect(runningCtx(narrationBlock)).toBe(settledCtx(narrationBlock));
  // Withdrawing answer_guidance invalidates ask_human without invalidating unrelated execBlock.
  expect(settledCtx(guidanceBlock)).not.toBe(withdrawnCtx(guidanceBlock));
  expect(settledCtx(execBlock)).toBe(withdrawnCtx(execBlock));

  // Adding a sibling await_agents in llmRound 1 invalidates spawn_agents, NOT llmRound 0 execBlock.
  const withAwait = makeTurn('running', [
    execBlock.round!, guidanceBlock.round!, swarmBlock.round!,
    { toolCallId: 'aw1', toolName: 'await_agents', llmRound: 1, status: 'done', toolContent: '{"ok":true}' },
  ]);
  const awaitCtx = createBlockTurnContext(withAwait);
  expect(runningCtx(swarmBlock)).not.toBe(awaitCtx(swarmBlock));
  expect(runningCtx(execBlock)).toBe(awaitCtx(execBlock));

  // Adding a sibling in llmRound 0 invalidates llmRound 0 tool blocks (for sibling title discriminators).
  const withSameRoundSibling = makeTurn('running', [
    execBlock.round!, guidanceBlock.round!, swarmBlock.round!,
    { toolCallId: 'other', toolName: 'read_files', llmRound: 0, status: 'done' },
  ]);
  expect(runningCtx(execBlock)).not.toBe(createBlockTurnContext(withSameRoundSibling)(execBlock));
});
