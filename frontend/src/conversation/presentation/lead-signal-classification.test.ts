import { describe, expect, it } from 'vitest';
import type { TurnRecord } from '../../api/conversation-sync.generated';
import { createTurnState } from '../domain/turn-store';
import { selectConversationViewModel, type ConversationTurnViewModel } from './conversation-view-model';
import { groupedTurnLayout } from './grouped-turn-layout';
import {
  classifyInternalWakeTurn,
  humanizeCoordinatorToolName,
  humanizeCoordinatorToolsList,
  isCoordinatorIdleWaitProse,
  isSilentBackgroundTurn,
  stripAssistantControlTokens,
  summarizeSilentBackgroundTurn,
} from './lead-signal-classification';

const localize = (key: string, fallback: string, args?: Readonly<Record<string, string | number>>): string => {
  let out = fallback || key;
  if (args) {
    for (const [k, v] of Object.entries(args)) {
      out = out.replaceAll(`{${k}}`, String(v));
    }
  }
  return out;
};

function makeTurn(overrides: Partial<TurnRecord> & {
  projection?: TurnRecord['projection'];
} = {}): ConversationTurnViewModel {
  const convId = overrides.conversationId ?? 'coordinator-demo';
  const turn: TurnRecord = {
    turnId: overrides.turnId ?? 'turn-1',
    presentationId: overrides.presentationId ?? overrides.turnId ?? 'turn-1',
    conversationId: convId,
    laneId: 'main',
    ordinal: 1,
    actor: overrides.actor ?? 'virtual_user',
    kind: overrides.kind ?? 'input',
    runId: '',
    status: overrides.status ?? 'completed',
    currentAttemptId: null,
    createdAt: 1000,
    updatedAt: 2000,
    projectionRevision: 1,
    settlement: overrides.settlement ?? {},
    projection: overrides.projection ?? {},
  };
  const state = createTurnState(convId);
  state.turnsById[turn.turnId] = turn;
  state.laneOrder.main = [turn.turnId];
  return selectConversationViewModel(state).mainLane.turns[0];
}

describe('stripAssistantControlTokens', () => {
  it('strips [END_TURN: ...] control markers while preserving human prose', () => {
    expect(stripAssistantControlTokens('已准备好，请拍板。\n\n[END_TURN: awaiting_human]')).toEqual({
      cleaned: '已准备好，请拍板。',
      isSilent: false,
      endTurnReason: 'awaiting_human',
    });
    expect(stripAssistantControlTokens('All tasks verified. [END_TURN: done]')).toEqual({
      cleaned: 'All tasks verified.',
      isSilent: false,
      endTurnReason: 'done',
    });
  });

  it('recognizes bare [SILENT] turns and strips them to empty text', () => {
    expect(stripAssistantControlTokens('[SILENT]')).toEqual({
      cleaned: '',
      isSilent: true,
      endTurnReason: null,
    });
    expect(stripAssistantControlTokens('  [SILENT]\n[END_TURN: done]  ')).toEqual({
      cleaned: '',
      isSilent: true,
      endTurnReason: 'done',
    });
  });
});

describe('classifyInternalWakeTurn', () => {
  it('reads Rust-projected wakeEvent directly without client regex heuristics', () => {
    const workerDone = makeTurn({
      actor: 'virtual_user',
      projection: {
        content: '[Worker Settlement Notice]\nstatus=completed assignment_id=asgn-9988',
        wakeEvent: {
          kind: 'worker_settlement',
          tone: 'success',
          labelKey: 'conversation.wake.workerCompleted',
          labelFallback: 'Task completed',
          summary: 'Fix login redirect loop',
        },
      },
    });
    expect(classifyInternalWakeTurn(workerDone)).toEqual({
      kind: 'worker_settlement',
      tone: 'success',
      labelKey: 'conversation.wake.workerCompleted',
      labelFallback: 'Task completed',
      summary: 'Fix login redirect loop',
    });

    const workerFailed = makeTurn({
      actor: 'virtual_user',
      projection: {
        content: '[Worker Settlement Notice]',
        wakeEvent: {
          kind: 'worker_settlement',
          tone: 'danger',
          labelKey: 'conversation.wake.workerFailed',
          labelFallback: 'Task failed',
          summary: 'Build iOS package',
        },
      },
    });
    expect(classifyInternalWakeTurn(workerFailed)?.tone).toBe('danger');
    expect(classifyInternalWakeTurn(workerFailed)?.labelKey).toBe('conversation.wake.workerFailed');

    const watchdogWarn = makeTurn({
      actor: 'virtual_user',
      projection: {
        content: '[Watchdog Notice · severity=warning]',
        wakeEvent: {
          kind: 'watchdog_alert',
          tone: 'warning',
          labelKey: 'conversation.wake.watchdogAlert',
          labelFallback: 'Health alert',
          summary: 'knowledge-restored lead idle for 25m',
        },
      },
    });
    expect(classifyInternalWakeTurn(watchdogWarn)).toEqual({
      kind: 'watchdog_alert',
      tone: 'warning',
      labelKey: 'conversation.wake.watchdogAlert',
      labelFallback: 'Health alert',
      summary: 'knowledge-restored lead idle for 25m',
    });

    const watchEvent = makeTurn({
      actor: 'virtual_user',
      projection: {
        content: '[Conversation Watch Event]',
        wakeEvent: {
          kind: 'watch_event',
          tone: 'info',
          labelKey: 'conversation.wake.watchEvent',
          labelFallback: 'Session update',
          summary: 'waiting_for_user · Worker requested approval for migration',
        },
      },
    });
    const classifiedWatch = classifyInternalWakeTurn(watchEvent);
    expect(classifiedWatch?.kind).toBe('watch_event');
    expect(classifiedWatch?.summary).toBe('waiting_for_user · Worker requested approval for migration');

    const reportRelay = makeTurn({
      actor: 'human',
      kind: 'router_report_notice',
      projection: {
        origin: { blockId: 'origin', initiator: 'peer', sourceConversationId: 'coordinator-proj' },
        content: '[Project report relay]',
        wakeEvent: {
          kind: 'project_report',
          tone: 'success',
          labelKey: 'conversation.wake.projectReport',
          labelFallback: 'Project report',
          summary: 'ToFu · Shipped v2 search ranking',
        },
      },
    });
    expect(classifyInternalWakeTurn(reportRelay)).toEqual({
      kind: 'project_report',
      tone: 'success',
      labelKey: 'conversation.wake.projectReport',
      labelFallback: 'Project report',
      summary: 'ToFu · Shipped v2 search ranking',
    });

    const scheduledReview = makeTurn({
      actor: 'virtual_user',
      projection: {
        origin: { blockId: 'origin', initiator: 'proactive' },
        content: 'Scheduled Watchdog review: inspect active leads and stalled workers.',
        wakeEvent: {
          kind: 'watchdog_check',
          tone: 'muted',
          labelKey: 'conversation.wake.watchdogCheck',
          labelFallback: 'Scheduled check',
          summary: 'inspect active leads and stalled workers.',
        },
      },
    });
    expect(classifyInternalWakeTurn(scheduledReview)?.kind).toBe('watchdog_check');
  });

  it('never folds genuine human turns, verbatim router forwards, or autonomous mode turns', () => {
    const humanMsg = makeTurn({
      actor: 'human',
      projection: { content: '帮我看下今天各项目进展' },
    });
    expect(classifyInternalWakeTurn(humanMsg)).toBeNull();

    const forwarded = makeTurn({
      actor: 'human',
      projection: {
        origin: {
          blockId: 'origin',
          initiator: 'peer',
          forwardedFrom: { conversationId: 'coordinator-router', turnId: 'orig-1' },
        },
        content: '[Worker Settlement Notice] quoted by user verbatim',
      },
    });
    expect(classifyInternalWakeTurn(forwarded)).toBeNull();

    const autopilotTurn = makeTurn({
      actor: 'virtual_user',
      projection: {
        origin: { blockId: 'origin', initiator: 'autopilot' },
        content: 'Please verify the test output and fix any remaining warnings.',
      },
    });
    expect(classifyInternalWakeTurn(autopilotTurn)).toBeNull();
  });
});

describe('silent background turns & idle-wait detection', () => {
  it('strips [SILENT] in view-model blocks, marks turn silent, and folds its tool panel', () => {
    const turn = makeTurn({
      actor: 'assistant',
      kind: 'reply',
      status: 'completed',
      settlement: { outcome: 'completed', silent: true },
      projection: {
        content: '[SILENT]',
        segments: [
          {
            type: 'tool_use',
            blockId: 'tool:c1',
            id: 'c1',
            name: 'poll',
            input: {},
            result: { status: 'done', content: '{}' },
          },
          {
            type: 'tool_use',
            blockId: 'tool:c2',
            id: 'c2',
            name: 'update_task_progress',
            input: {},
            result: { status: 'done', content: '{}' },
          },
          {
            type: 'text',
            blockId: 'text:terminal',
            text: '[SILENT]',
            terminal: true,
            deliverable: true,
          },
        ],
      },
    });

    expect(turn.blocks.some((b) => b.kind === 'text')).toBe(false);
    expect(isSilentBackgroundTurn(turn)).toBe(true);
    expect(summarizeSilentBackgroundTurn(turn, localize)).toBe(
      'Handled in background · Check worker status · Update progress',
    );
    expect(turn.actions.map((a) => a.action)).toEqual(['copy', 'delete']);

    const layout = groupedTurnLayout(turn);
    expect(layout?.panel?.defaultOpen).toBe(false);
  });

  it('reads Rust-projected controlOutcome.idleWait without regex guessing', () => {
    const watchdogIdle = makeTurn({
      conversationId: 'coordinator-watchdog-1',
      actor: 'assistant',
      kind: 'reply',
      projection: {
        content: 'No action taken, nothing pending. [END_TURN: done]',
        controlOutcome: {
          silent: false,
          endTurnReason: 'done',
          idleWait: true,
          displayContent: 'No action taken, nothing pending.',
        },
        segments: [{ type: 'text', blockId: 'text:terminal', text: 'No action taken, nothing pending. [END_TURN: done]', terminal: true, deliverable: true }],
      },
    });
    expect(isCoordinatorIdleWaitProse('No action taken, nothing pending. [END_TURN: done]', watchdogIdle)).toBe(true);

    const ordinaryChat = makeTurn({
      conversationId: 'conv-regular-123',
      actor: 'assistant',
      kind: 'reply',
      projection: { content: 'No action taken, nothing pending.' },
    });
    expect(isCoordinatorIdleWaitProse('No action taken, nothing pending.', ordinaryChat)).toBe(false);
  });
});

describe('coordinator tool humanization', () => {
  it('maps internal coordinator tools to plain language and leaves generic tools exact', () => {
    expect(humanizeCoordinatorToolName('review_project_work', localize)).toBe('Review result');
    expect(humanizeCoordinatorToolName('run_command', localize)).toBeNull();
    expect(humanizeCoordinatorToolsList('review_project_work, project_memory, poll', localize))
      .toBe('Review result, Project memory, Check worker status');
    expect(humanizeCoordinatorToolsList('read_file, run_command', localize))
      .toBe('read_file, run_command');
  });
});
