import { describe, expect, it } from 'vitest';
import { toolSummaryIdentity } from './tool-summary-identity';
import type { ConversationBlockViewModel } from './view-model/types';

function toolBlock(round: Record<string, unknown>): ConversationBlockViewModel {
  return {
    kind: 'tool',
    blockId: 'block-1',
    source: {},
    round,
  } as unknown as ConversationBlockViewModel;
}

describe('toolSummaryIdentity missing-details honesty', () => {
  it('never exposes a bare shell prompt or serialized argument preview as intent', () => {
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'external_tool', query: '$',
    })).intent).toBe('external_tool');
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'external_tool', query: '', status: 'done',
    })).intent).toBe('external_tool');
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'run_command', query: '$',
    })).intent).toBe('run_command');
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'run_command', query: '{"command":"ls -la"}',
    })).intent).toBe('run_command');
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'code_exec', query: '{"code":"return 1;"}',
    })).intent).toBe('code_exec');
  });

  it('keeps recorded native queries and descriptions', () => {
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'run_command', query: '$ cargo test', toolArgs: '{"command":"cargo test"}',
    })).intent).toBe('$ cargo test');
    expect(toolSummaryIdentity(toolBlock({
      toolName: 'run_command', query: '$', toolArgs: '{"command":"cargo test","description":"Run tests"}',
    })).intent).toBe('Run tests');
  });
});
