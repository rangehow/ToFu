/**
 * Cross-layer contract: real Rust engine output -> frontend projection.
 *
 * `rust-tool-rounds.fixture.json` is the `toolRounds` array projected by the
 * resident engine's `LiveProjection` from events a real session published
 * while running the production execute gateway (regenerate with
 * `TOFU_TOOL_ROUNDS_FIXTURE_OUT=<path> cargo test -p tofu-core-rs --test
 * engine_loop execute_batch_children_reach_the_live_projection_as_real_rounds`).
 * Segments below are the thin `tool_use` mapping the storage authority
 * synthesizes from those rounds (`visible_tool_segment` in tofu-db):
 * input is the round's `toolArgs` verbatim (a JSON string here, as Rust
 * emits it). If the Rust producer or projection regresses, this test fails
 * in the frontend; if the frontend classification regresses, it fails here
 * too — neither side can stay green alone.
 */
import { describe, expect, it } from 'vitest';

import type { TurnRecord, TurnToolRound } from '../../../api/conversation-sync.generated';
import { executionGatewayMode } from '../execution-gateway';
import { selectTurnBlocks } from './turn-blocks';
import fixture from './rust-tool-rounds.fixture.json';

const rounds = fixture.toolRounds as unknown as TurnToolRound[];

const segments = rounds
  .filter(round => round._programSynthetic !== true)
  .map(round => ({
    type: 'tool_use' as const,
    blockId: `tool:${round.toolCallId}`,
    id: round.toolCallId,
    name: round.toolName,
    input: round.toolArgs,
    llmRound: round.llmRound ?? null,
    roundNum: round.roundNum,
    result: {
      status: round.status,
      ...(round.toolContent != null ? {} : { content: round.toolContent ?? null }),
    },
  }));

function rustTurn(): TurnRecord {
  return {
    turnId: 'turn-rust-fixture',
    status: 'completed',
    projection: {
      content: fixture.content,
      toolRounds: rounds,
      segments,
    },
  } as unknown as TurnRecord;
}

describe('rust-projected execute batch (cross-layer fixture)', () => {
  it('classifies the real Rust shell row as batch from its string toolArgs', () => {
    const shell = rounds.find(round => round.toolName === 'execute');
    expect(shell).toBeDefined();
    expect(executionGatewayMode(shell)).toBe('batch');
  });

  it('renders the child tool and hides the execute shell', () => {
    const blocks = selectTurnBlocks(rustTurn());
    const tools = blocks.filter(block => block.kind === 'tool');
    expect(tools.map(block => (block.kind === 'tool' ? block.name : ''))).toEqual(['read_files']);
    expect(tools[0]).toMatchObject({ toolCallId: 'call-exec__gw_0' });
  });

  it('keeps the child parent edge from the Rust projection', () => {
    const child = rounds.find(round => round.toolName === 'read_files');
    expect(child).toMatchObject({
      parentToolCallId: 'call-exec',
      query: 'hello.txt',
      llmRound: 0,
      status: 'done',
    });
  });
});
