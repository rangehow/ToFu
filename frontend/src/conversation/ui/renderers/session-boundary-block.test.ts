// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import type {
  ConversationLaneViewModel,
  SessionBoundaryBlockViewModel,
} from '../../presentation/conversation-view-model';
import type { ClassicConversationRendererPorts } from './ports';
import { renderSessionBoundaryBlock } from './session-boundary-block';

function makePorts(): ClassicConversationRendererPorts {
  return {
    renderSafeMarkdownHtml: (md) => md,
    localizedText: (key, fallback, vars) => {
      if (key === 'sessionClear.boundaryTitleHandoff') return `Fresh session · Epoch ${vars?.epoch}`;
      if (key === 'sessionClear.boundaryTitleBlank') return `Blank session · Epoch ${vars?.epoch}`;
      if (key === 'sessionClear.chipOpenTasks') return `${vars?.n} open tasks`;
      if (key === 'sessionClear.chipActiveWorkers') return `${vars?.n} active workers`;
      if (key === 'sessionClear.chipOpenQuestions') return `${vars?.n} open questions`;
      if (key === 'sessionClear.chipDeliverables') return `${vars?.n} deliverables`;
      if (key === 'sessionClear.viewEarlierHistory') return `View earlier history (${vars?.n} turns)`;
      return fallback;
    },
  };
}

function makeLane(
  firstTurnId: string,
  hasMore: boolean,
): ConversationLaneViewModel {
  return {
    laneId: 'main',
    turns: [{ turnId: firstTurnId } as never],
    history: {
      hasMore,
      nextBeforeOrdinal: hasMore ? 48 : null,
      totalTurns: 49,
    },
  } as unknown as ConversationLaneViewModel;
}

describe('renderSessionBoundaryBlock', () => {
  it('renders handoff divider with continuity chips, details, and on-demand history button', () => {
    const node = document.createElement('section');
    const block: SessionBoundaryBlockViewModel = {
      blockId: 'session-boundary',
      kind: 'session-boundary',
      identitySource: 'contract',
      source: {},
      turnId: 'sb_1',
      ordinal: 48,
      value: {
        blockId: 'session-boundary',
        epoch: 1,
        mode: 'handoff',
        clearedAt: 1735200000000,
        floorOrdinal: 48,
        archivedTurnCount: 48,
        handoff: {
          openTasks: [{ id: 't1', title: 'Run ACL ablations', status: 'in_progress' }],
          activeWorkers: [{ id: 'w1', title: 'GPU eval worker', status: 'running' }],
          openQuestions: [{ id: 'q1', title: 'Confirm dataset split', status: 'open' }],
          deliverablesCount: 2,
          stateBrief: 'Baseline table complete.',
          recentIntent: ['User: Prioritize ablation table'],
        },
      },
    };

    renderSessionBoundaryBlock(node, block, makePorts(), makeLane('sb_1', true));

    expect(node.querySelector('.session-boundary-title')?.textContent).toBe('Fresh session · Epoch 1');
    const chips = [...node.querySelectorAll('.session-boundary-chip')].map((el) => el.textContent);
    expect(chips).toEqual([
      '1 open tasks',
      '1 active workers',
      '1 open questions',
      '2 deliverables',
    ]);
    const histBtn = node.querySelector<HTMLButtonElement>('.session-boundary-history-btn');
    expect(histBtn).not.toBeNull();
    expect(histBtn?.dataset.conversationWindowAction).toBe('earlier');
    expect(histBtn?.dataset.laneId).toBe('main');
    expect(histBtn?.textContent).toBe('View earlier history (48 turns)');

    expect(node.querySelector('.session-boundary-details')?.textContent).toContain('Run ACL ablations');
    expect(node.querySelector('.session-boundary-details')?.textContent).toContain('Baseline table complete.');
  });

  it('hides earlier history button once pre-floor turns are already prepended above the boundary', () => {
    const node = document.createElement('section');
    const block: SessionBoundaryBlockViewModel = {
      blockId: 'session-boundary',
      kind: 'session-boundary',
      identitySource: 'contract',
      source: {},
      turnId: 'sb_1',
      ordinal: 48,
      value: {
        blockId: 'session-boundary',
        epoch: 2,
        mode: 'blank',
        clearedAt: 1735200000000,
        floorOrdinal: 48,
        archivedTurnCount: 48,
      },
    };

    renderSessionBoundaryBlock(node, block, makePorts(), makeLane('turn_before_floor', true));

    expect(node.querySelector('.session-boundary-title')?.textContent).toBe('Blank session · Epoch 2');
    expect(node.querySelector('.session-boundary-history-btn')).toBeNull();
    expect(node.querySelector('.session-boundary-details')).toBeNull();
  });
});
