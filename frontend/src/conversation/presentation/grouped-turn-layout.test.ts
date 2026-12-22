/** Grouped reply zones: one reasoning summary, one tool panel, then prose. */
import { describe, expect, it } from 'vitest';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from './conversation-view-model';
import {
  entryRegions, groupedTurnEntries, groupedTurnLayout, interimNarrationIds, TOOL_PANEL_BLOCK_ID,
  type GroupedTurnEntry,
} from './grouped-turn-layout';
import type { ConversationTurnViewModel } from './view-model/types';

const scope = { attemptId: 'attempt-1', taskId: 'task-1' };

function tool(id: string, llmRound: number, status = 'done') {
  return {
    type: 'tool_use', blockId: id, id, name: 'read_files', llmRound, ...scope,
    input: { path: `${id}.ts` }, result: { content: id, status },
    _round: { toolName: 'read_files', toolCallId: id, status, llmRound, ...scope, results: [{ exitCode: 0 }] },
  };
}

function reply(
  status: string, extra: Record<string, unknown> = {}, settlement: Record<string, unknown> = {},
): ConversationTurnViewModel {
  const state = createTurnState('conv');
  state.turnsById.reply = {
    turnId: 'reply', presentationId: 'reply', runId: '', conversationId: 'conv', laneId: 'main', ordinal: 1,
    actor: 'assistant', kind: 'reply', status, currentAttemptId: null,
    projectionRevision: 1, createdAt: 1, updatedAt: 2, settlement,
    projection: {
      content: 'Final answer.',
      segments: [
        { type: 'thinking', blockId: 'think-0', llmRound: 0, ...scope, text: 'Plan the reads.' },
        { type: 'text', blockId: 'narrate-0', llmRound: 0, ...scope, text: 'Reading the engine first.' },
        tool('tool-a', 0),
        { type: 'thinking', blockId: 'think-1', llmRound: 1, ...scope, text: 'Compare both files.' },
        tool('tool-b', 1),
        tool('tool-c', 1, 'error'),
        { type: 'text', blockId: 'answer', llmRound: 2, ...scope, text: 'Final answer.', terminal: true, deliverable: true },
      ],
      activityTimeline: { entries: [{
        id: 'retry-1', spanId: 'retry-1', seq: 1, occurredAt: 1, kind: 'model', status: 'failed',
        severity: 'error', count: 1, summary: 'Model request failed', ...scope, anchorBlockId: 'tool-a',
      }] },
      ...extra,
    },
  } as never;
  state.laneOrder.main = ['reply'];
  return selectConversationViewModel(state).mainLane.turns[0];
}

const ids = (entries: ReadonlyArray<{ blockId: string }>) => entries.map(entry => entry.blockId);

describe('grouped turn layout', () => {
  it('separates reasoning, the tool panel and prose; a closed panel mounts no calls', () => {
    const layout = groupedTurnLayout(reply('completed'))!;
    expect(layout.thinking?.memberBlockIds).toEqual(['think-0', 'think-1']);
    expect(layout.thinking?.markdown).toBe('Plan the reads.\n\nCompare both files.');
    expect(ids(groupedTurnEntries(layout, false)))
      .toEqual(['think-0', TOOL_PANEL_BLOCK_ID, 'narrate-0', 'answer']);
  });

  it('keeps a live owner steer in the transcript flow even while the tool panel is closed', () => {
    const layout = groupedTurnLayout(reply('running', {
      _userSteerInjects: [{
        blockId: 'injection:user-steer:tmp_steer_1',
        commandId: 'tmp_steer_1',
        count: 1,
        deliveryState: 'pending',
        previews: [{ text: '你们要配合' }],
        author: { actor: 'human', text: '你们要配合' },
      }],
    }))!;
    expect(layout.content.some(block => block.kind === 'injections' && block.channel === 'user-steer'))
      .toBe(true);
    expect(layout.process.some(block => block.kind === 'injections')).toBe(false);
    expect(ids(groupedTurnEntries(layout, false))).toContain('injection:user-steer:tmp_steer_1');
  });

  it('keeps chronology inside the panel so a failure sits below the call it followed', () => {
    const layout = groupedTurnLayout(reply('completed'))!;
    expect(ids(groupedTurnEntries(layout, true))).toEqual([
      'think-0', TOOL_PANEL_BLOCK_ID, 'tool-a', 'activity:retry-1', 'tool-b', 'tool-c', 'narrate-0', 'answer',
    ]);
    expect(layout.panel).toEqual({
      toolCount: 3, roundCount: 2, errorCount: 2,
      activity: { read: 3, run: 0, edit: 0, other: 0 },
      active: false, defaultOpen: false,
    });
  });

  it('keeps the Turn failure after the prose, outside the panel and its error count', () => {
    const failed = reply('failed', {}, { error: { kind: 'provider_error', message: 'Upstream failed' } });
    const layout = groupedTurnLayout(failed)!;
    expect(ids(layout.trail)).toEqual(['activity:terminal-error']);
    expect(layout.panel!.errorCount).toBe(2);
    expect(ids(groupedTurnEntries(layout, false)).slice(-2)).toEqual(['answer', 'activity:terminal-error']);
  });

  it('folds by default only a completed reply with its own answer and nothing pending', () => {
    expect(groupedTurnLayout(reply('running'))!.panel!.defaultOpen).toBe(true);
    expect(groupedTurnLayout(reply('failed'))!.panel!.defaultOpen).toBe(true);
    expect(groupedTurnLayout(reply('interrupted'))!.panel!.defaultOpen).toBe(true);
    expect(groupedTurnLayout(reply('completed'))!.panel!.defaultOpen).toBe(false);
    // Without an explicit answer the calls are the reply's content.
    const toolsOnly = reply('completed', { content: '', segments: [tool('tool-a', 0), tool('tool-b', 1)] });
    expect(groupedTurnLayout(toolsOnly)!.panel!.defaultOpen).toBe(true);
    // A pending proposal renders outside the panel, so it does not hold it open.
    const proposal = groupedTurnLayout(reply('completed', { proposedPlan: {
      blockId: 'proposed-plan', planId: 'plan-1', revision: 1, format: 'markdown', text: '1. Ship it.',
    } }))!;
    expect(proposal.panel!.defaultOpen).toBe(false);
    expect(ids(proposal.content)).toContain('proposed-plan');
  });

  it('folds interim narration by the same settlement, independent of the calls', () => {
    expect(groupedTurnLayout(reply('running'))!.narrationDefaultOpen).toBe(true);
    expect(groupedTurnLayout(reply('failed'))!.narrationDefaultOpen).toBe(true);
    expect(groupedTurnLayout(reply('completed'))!.narrationDefaultOpen).toBe(false);
    // Without an explicit answer the narration is the reply's content.
    const unanswered = reply('completed', { content: '', segments: [
      { type: 'text', blockId: 'narrate-0', llmRound: 0, ...scope, text: 'Reading.' },
      tool('tool-a', 0),
      { type: 'text', blockId: 'narrate-1', llmRound: 1, ...scope, text: 'Still reading.' },
    ] });
    expect(groupedTurnLayout(unanswered)!.narrationDefaultOpen).toBe(true);
    // A call still running keeps the panel open; the settled notes still fold.
    const running = groupedTurnLayout(reply('completed', { segments: [
      { type: 'text', blockId: 'narrate-0', llmRound: 0, ...scope, text: 'Starting the watcher.' },
      tool('tool-a', 0, 'running'),
      { type: 'text', blockId: 'answer', llmRound: 1, ...scope, text: 'Final answer.', terminal: true, deliverable: true },
    ] }))!;
    expect(running.panel!.defaultOpen).toBe(true);
    expect(running.narrationDefaultOpen).toBe(false);
  });

  it('windows calls and prose-with-receipts as separate regions and pins only the head', () => {
    const failed = reply('failed', {}, { error: { kind: 'provider_error', message: 'Upstream failed' } });
    const layout = groupedTurnLayout(failed)!;
    const open = groupedTurnEntries(layout, true);
    // think-0 and the header are pinned; the terminal failure closes the prose.
    expect(entryRegions(open)).toEqual([
      { kind: 'process', start: 2, end: 6 },
      { kind: 'prose', start: 6, end: 9 },
    ]);
    expect(ids(open.slice(2, 6))).toEqual(['tool-a', 'activity:retry-1', 'tool-b', 'tool-c']);
    expect(ids(open.slice(6))).toEqual(['narrate-0', 'answer', 'activity:terminal-error']);
    expect(entryRegions(groupedTurnEntries(layout, false))).toEqual([{ kind: 'prose', start: 2, end: 5 }]);
    expect(entryRegions(failed.blocks)).toEqual([{ kind: 'turn', start: 0, end: failed.blocks.length }]);
  });

  it('never gathers Coordinator reports into the narration well', () => {
    const report = (blockId: string) => ({ kind: 'coordinator-report', blockId }) as GroupedTurnEntry;
    const text = (blockId: string, answer = false) => (
      { kind: 'text', blockId, deliverable: answer, terminal: answer }) as GroupedTurnEntry;
    const panel = { kind: 'tool-panel', blockId: TOOL_PANEL_BLOCK_ID } as GroupedTurnEntry;
    expect([...interimNarrationIds([panel, text('say-0'), text('say-1'), text('answer', true), report('r1')])])
      .toEqual(['say-0', 'say-1']);
    expect([...interimNarrationIds([report('r1'), text('answer', true)])]).toEqual([]);
  });

  it('reads Coordinator reports after the reply prose, in their own order', () => {
    const turn = {
      turnId: 'reply', role: 'assistant', status: 'completed', commandPending: null,
      metadata: {}, blocks: [
        { kind: 'text', blockId: 'say-0', markdown: 'Working.', deliverable: false, terminal: false },
        { kind: 'coordinator-report', blockId: 'r1' },
        { kind: 'text', blockId: 'say-1', markdown: 'More.', deliverable: false, terminal: false },
        { kind: 'coordinator-report', blockId: 'r2' },
        { kind: 'text', blockId: 'answer', markdown: 'Done.', deliverable: true, terminal: true },
      ],
    } as unknown as ConversationTurnViewModel;
    const entries = groupedTurnEntries(groupedTurnLayout(turn)!, false);
    expect(ids(entries)).toEqual(['say-0', 'say-1', 'answer', 'r1', 'r2']);
    expect([...interimNarrationIds(entries)]).toEqual(['say-0', 'say-1']);
  });

  it('memoizes entries per immutable Turn and panel state', () => {
    const turn = reply('completed');
    const layout = groupedTurnLayout(turn)!;
    expect(groupedTurnLayout(turn)).toBe(layout);
    expect(groupedTurnEntries(layout, true)).toBe(groupedTurnEntries(layout, true));
    expect(groupedTurnEntries(layout, false)).not.toBe(groupedTurnEntries(layout, true));
  });

  it('renders process rows inline without a panel when a reply made no calls', () => {
    const state = createTurnState('conv');
    state.turnsById.reply = {
      turnId: 'reply', presentationId: 'reply', runId: '', conversationId: 'conv', laneId: 'main', ordinal: 1,
      actor: 'assistant', kind: 'reply', status: 'completed', currentAttemptId: null,
      projectionRevision: 1, createdAt: 1, updatedAt: 2, settlement: {},
      projection: {
        content: 'Answer.',
        segments: [{ type: 'text', blockId: 'answer', llmRound: 0, ...scope, text: 'Answer.', terminal: true, deliverable: true }],
        activityTimeline: { entries: [{
          id: 'wait', spanId: 'wait', seq: 1, occurredAt: 1, kind: 'status', status: 'waiting',
          severity: 'warning', count: 1, summary: 'Rate limited', ...scope, phase: 'retrying',
        }] },
      },
    } as never;
    state.laneOrder.main = ['reply'];
    const layout = groupedTurnLayout(selectConversationViewModel(state).mainLane.turns[0])!;
    expect(layout.panel).toBeNull();
    expect(ids(groupedTurnEntries(layout, false))).toEqual(['activity:wait', 'answer']);
  });

  it('groups an agentic input Turn with the same zones as a reply', () => {
    const state = createTurnState('conv');
    state.turnsById.vu = {
      turnId: 'vu', presentationId: 'vu', runId: 'run', conversationId: 'conv', laneId: 'main', ordinal: 0,
      actor: 'virtual_user', kind: 'autopilot_virtual_user', status: 'completed', currentAttemptId: null,
      projectionRevision: 1, createdAt: 1, updatedAt: 2, settlement: {},
      projection: {
        content: 'Verified; continue.',
        segments: [
          { type: 'thinking', blockId: 'think-0', llmRound: 0, ...scope, text: 'Verify the workspace.' },
          { type: 'text', blockId: 'narrate-0', llmRound: 0, ...scope, text: 'Checking the workspace first.' },
          tool('tool-a', 0),
          { type: 'system_note', blockId: 'note-0', llmRound: 1, ...scope, text: 'Directory rules' },
          { type: 'thinking', blockId: 'think-1', llmRound: 1, ...scope, text: 'Compare the results.' },
          tool('tool-b', 1),
          { type: 'text', blockId: 'answer', llmRound: 2, ...scope, text: 'Verified; continue.', terminal: true, deliverable: true },
        ],
      },
    } as never;
    state.laneOrder.main = ['vu'];
    const turn = selectConversationViewModel(state).mainLane.turns[0];
    const layout = groupedTurnLayout(turn)!;
    expect(layout.thinking?.memberBlockIds).toEqual(['think-0', 'think-1']);
    expect(layout.panel).toEqual({
      toolCount: 2, roundCount: 2, errorCount: 0,
      activity: { read: 2, run: 0, edit: 0, other: 0 },
      active: false, defaultOpen: false,
    });
    expect(ids(groupedTurnEntries(layout, false)))
      .toEqual(['think-0', TOOL_PANEL_BLOCK_ID, 'narrate-0', 'answer']);
    expect(ids(groupedTurnEntries(layout, true))).toEqual([
      'think-0', TOOL_PANEL_BLOCK_ID, 'tool-a', 'note-0', 'tool-b', 'narrate-0', 'answer',
    ]);
    expect([...interimNarrationIds(groupedTurnEntries(layout, false))]).toEqual(['narrate-0']);
  });

  it('groups a critic input Turn with process evidence', () => {
    const state = createTurnState('conv');
    state.turnsById.critic = {
      turnId: 'critic', presentationId: 'critic', runId: 'run', conversationId: 'conv', laneId: 'main', ordinal: 0,
      actor: 'critic', kind: 'flow_node', status: 'running', currentAttemptId: null,
      projectionRevision: 1, createdAt: 1, updatedAt: 2, settlement: {},
      projection: {
        segments: [
          { type: 'thinking', blockId: 'think-0', llmRound: 0, ...scope, text: 'Check the claim.' },
          tool('tool-a', 0, 'running'),
          { type: 'text', blockId: 'verdict', llmRound: 1, ...scope, text: 'Still checking.', terminal: true, deliverable: true },
        ],
        content: 'Still checking.',
      },
    } as never;
    state.laneOrder.main = ['critic'];
    const layout = groupedTurnLayout(selectConversationViewModel(state).mainLane.turns[0])!;
    expect(layout.thinking?.memberBlockIds).toEqual(['think-0']);
    expect(layout.panel!.defaultOpen).toBe(true);
  });

  it('leaves a plain input Turn in authored order', () => {
    const state = createTurnState('conv');
    state.turnsById.input = {
      turnId: 'input', presentationId: 'input', runId: '', conversationId: 'conv', laneId: 'main', ordinal: 0,
      actor: 'human', kind: 'input', status: 'completed', currentAttemptId: null,
      projectionRevision: 1, createdAt: 1, updatedAt: 1, settlement: {}, projection: { content: 'Hi' },
    } as never;
    state.turnsById.vu = {
      turnId: 'vu', presentationId: 'vu', runId: '', conversationId: 'conv', laneId: 'main', ordinal: 1,
      actor: 'virtual_user', kind: 'autopilot_virtual_user', status: 'completed', currentAttemptId: null,
      projectionRevision: 1, createdAt: 1, updatedAt: 1, settlement: {}, projection: { content: 'Continue.' },
    } as never;
    state.laneOrder.main = ['input', 'vu'];
    const turns = selectConversationViewModel(state).mainLane.turns;
    expect(groupedTurnLayout(turns[0])).toBeNull();
    expect(groupedTurnLayout(turns[1])).toBeNull();
  });
});
