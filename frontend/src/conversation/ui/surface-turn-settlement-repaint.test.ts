// @vitest-environment jsdom
/** End-to-end Surface repaint on live terminal_settlement and empty-{} program batch grouping (B3, B5). */
import { describe, expect, it } from 'vitest';
import type { TurnRecord } from '../../api/conversation-sync.generated';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel } from '../presentation/conversation-view-model';
import { selectProgramBatches } from '../presentation/round-outline';
import { createConversationSurface } from './conversation-surface';
import { createClassicConversationRenderers } from './classic-conversation-renderers';

function makeState(turn: TurnRecord) {
  const state = createTurnState(turn.conversationId || 'conv');
  state.turnsById[turn.turnId] = turn;
  state.laneOrder.main = [turn.turnId];
  return state;
}

describe('live terminal_settlement repaints mounted tool cards without reload (B5)', () => {
  it('repaints an unchanged execute JS card from Waiting to start to Incomplete when the turn settles', () => {
    const container = document.createElement('main');
    document.body.appendChild(container);
    const renderers = createClassicConversationRenderers({
      renderSafeMarkdownHtml: source => source,
      localizedText: (_key, fallback) => fallback,
    });
    const surface = createConversationSurface(container, renderers);
    try {
      const baseTurn = {
        turnId: 'turn-exec', presentationId: 'turn-exec', runId: '', conversationId: 'conv',
        laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', status: 'running',
        currentAttemptId: 'att-1', projectionRevision: 1, createdAt: 1, updatedAt: 1,
        settlement: {},
        projection: {
          segments: [{
            type: 'tool_use', blockId: 'tool:exec-1', id: 'exec-1', name: 'execute',
            llmRound: 0, input: { input: 'return await tools.read_files({path:"a.ts"});' },
          }],
          toolRounds: [{
            roundNum: 1, llmRound: 0, toolCallId: 'exec-1', toolName: 'execute',
            toolArgs: { input: 'return await tools.read_files({path:"a.ts"});' }, status: 'running',
          }],
        },
      } as unknown as TurnRecord;

      surface.render(selectConversationViewModel(makeState(baseTurn)));
      expect(container.querySelector('.ptc-status')?.textContent).toBe('Waiting to start');

      // Live terminal_settlement arrives: turn.status flips to 'interrupted' while the tool block itself is unchanged.
      const settledTurn: TurnRecord = {
        ...baseTurn,
        status: 'interrupted',
        projectionRevision: 2,
        settlement: { outcome: 'interrupted' },
      } as unknown as TurnRecord;
      surface.render(selectConversationViewModel(makeState(settledTurn)));
      expect(container.querySelector('.ptc-status')?.textContent).toBe('Incomplete');
      expect(container.textContent).not.toContain('Waiting to start');
    } finally {
      surface.dispose();
      container.remove();
    }
  });

  it('repaints an unchanged ask_human card when terminal_settlement changes status or answer_guidance resume options', () => {
    const container = document.createElement('main');
    document.body.appendChild(container);
    let toolPaints = 0;
    const renderers = createClassicConversationRenderers({
      renderSafeMarkdownHtml: source => source,
      renderToolBlockHtml(block, turn) {
        if (block.kind === 'tool' && block.name === 'ask_human') {
          toolPaints += 1;
          const settled = !(turn.status === 'pending' || turn.status === 'running');
          const resumeOptions = turn.source?.settlement?.resumeOptions ?? [];
          const answerable = settled && resumeOptions.some(
            option => option?.operation === 'answer_guidance' && option?.anchor?.guidanceId === 'hg-1',
          );
          return `<div class="hg-card" data-settled="${String(settled)}" data-answerable="${String(answerable)}"></div>`;
        }
        return '<div class="other-tool"></div>';
      },
    });
    const surface = createConversationSurface(container, renderers);
    try {
      const baseTurn = {
        turnId: 'turn-hg', presentationId: 'turn-hg', runId: '', conversationId: 'conv',
        laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', status: 'running',
        currentAttemptId: 'att-1', projectionRevision: 1, createdAt: 1, updatedAt: 1,
        settlement: {},
        projection: {
          content: 'Thinking',
          segments: [
            { type: 'tool_use', blockId: 'tool:hg-1', id: 'hg-1', name: 'ask_human', llmRound: 0, input: {} },
            { type: 'text', blockId: 'text:terminal', text: 'Thinking', terminal: true, deliverable: true },
          ],
          toolRounds: [{
            roundNum: 1, llmRound: 0, toolCallId: 'hg-1', toolName: 'ask_human',
            guidanceId: 'hg-1', status: 'awaiting_human',
          }],
        },
      } as unknown as TurnRecord;

      surface.render(selectConversationViewModel(makeState(baseTurn)));
      expect(toolPaints).toBe(1);
      expect(container.querySelector('.hg-card')?.getAttribute('data-settled')).toBe('false');
      expect(container.querySelector('.hg-card')?.getAttribute('data-answerable')).toBe('false');

      // Streaming text delta on the live turn must NOT repaint the unchanged ask_human card.
      const streamedTurn: TurnRecord = {
        ...baseTurn,
        projectionRevision: 2,
        projection: {
          ...baseTurn.projection,
          content: 'Thinking more...',
          segments: [
            baseTurn.projection.segments![0],
            { type: 'text', blockId: 'text:terminal', text: 'Thinking more...', terminal: true, deliverable: true },
          ],
        },
      };
      surface.render(selectConversationViewModel(makeState(streamedTurn)));
      expect(toolPaints).toBe(1);

      // Settlement arrives with answer_guidance offer: card must immediately repaint.
      const answerableTurn: TurnRecord = {
        ...streamedTurn,
        status: 'interrupted',
        projectionRevision: 3,
        settlement: {
          outcome: 'interrupted',
          resumeOptions: [{ operation: 'answer_guidance', anchor: { guidanceId: 'hg-1' } }],
        },
      } as unknown as TurnRecord;
      surface.render(selectConversationViewModel(makeState(answerableTurn)));
      expect(toolPaints).toBe(2);
      expect(container.querySelector('.hg-card')?.getAttribute('data-settled')).toBe('true');
      expect(container.querySelector('.hg-card')?.getAttribute('data-answerable')).toBe('true');

      // Settlement updates to withdraw answer_guidance (same interrupted status): card repaints again.
      const expiredTurn: TurnRecord = {
        ...answerableTurn,
        projectionRevision: 4,
        settlement: { outcome: 'interrupted', resumeOptions: [] },
      } as unknown as TurnRecord;
      surface.render(selectConversationViewModel(makeState(expiredTurn)));
      expect(toolPaints).toBe(3);
      expect(container.querySelector('.hg-card')?.getAttribute('data-answerable')).toBe('false');
    } finally {
      surface.dispose();
      container.remove();
    }
  });
});

describe('round-outline program batch selection with empty {} segment.input (B3)', () => {
  it('groups sibling unified execute JS calls even when segment.input is an empty {} placeholder', () => {
    const turn = {
      turnId: 't-prog-batch', presentationId: 't-prog-batch', runId: '', conversationId: 'conv',
      laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', status: 'running',
      currentAttemptId: 'att-1', projectionRevision: 1, createdAt: 1, updatedAt: 1, settlement: {},
      projection: {
        segments: [
          { type: 'tool_use', blockId: 'tool:p1', id: 'p1', name: 'execute', llmRound: 2, input: {} },
          { type: 'tool_use', blockId: 'tool:p2', id: 'p2', name: 'execute', llmRound: 2, input: {} },
        ],
        toolRounds: [
          { roundNum: 1, llmRound: 2, toolCallId: 'p1', toolName: 'execute', status: 'running', toolArgs: { input: 'return 1;' } },
          { roundNum: 2, llmRound: 2, toolCallId: 'p2', toolName: 'execute', status: 'pending', toolArgs: { input: 'return 2;' } },
        ],
      },
    } as unknown as TurnRecord;
    const vm = selectConversationViewModel(makeState(turn)).mainLane.turns[0];
    const batches = selectProgramBatches(vm);
    expect(batches).toHaveLength(1);
    expect(batches[0].summary.programCount).toBe(2);
    expect(batches[0].blockIds).toEqual(['tool:p1', 'tool:p2']);
  });
});
