/** A whole-turn translation failure stays a visible fact until a retry or a translation replaces it. */
import { describe, expect, it } from 'vitest';
import type { TurnProjection, TurnRecord } from '../../../api/conversation-sync.generated';
import { createTurnState } from '../../domain/turn-store';
import { selectConversationViewModel } from '../conversation-view-model';
import { actionsFor, hasRecordedTurnReview } from './turn-metadata';
import type { TranslationActivity } from './types';

/* The verdict the whole-turn worker recorded on conv mwcuhvl0800rdd. */
const VERDICT = {
  reason: 'worker_error',
  error: 'Upstream rate-limit attempt budget exhausted (8/8)',
  at: 1794450199,
};

function reply(projection: TurnProjection = {}): TurnRecord {
  return { turnId: 'reply', presentationId: 'reply', conversationId: 'translation-failure',
    laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', runId: '', status: 'completed',
    currentAttemptId: null, createdAt: 1000, updatedAt: 2000, projectionRevision: 1, settlement: {},
    projection: { content: 'The answer', segments: [{ type: 'text', blockId: 'text:terminal',
      text: 'The answer', terminal: true, deliverable: true }], ...projection } };
}

function translationOf(turn: TurnRecord, activity?: TranslationActivity) {
  const state = createTurnState(turn.conversationId);
  state.turnsById[turn.turnId] = turn;
  state.laneOrder.main = [turn.turnId];
  const before = JSON.stringify(turn);
  const presentation = activity
    ? { translationActivityByTurn: new Map([[turn.turnId, activity]]) } : {};
  const translation = selectConversationViewModel(state, {}, presentation)
    .mainLane.turns[0].metadata.translation;
  expect(JSON.stringify(turn)).toBe(before);
  return translation;
}

describe('whole-turn translation failure', () => {
  it('surfaces the durable verdict after reload as a failed state with its cause', () => {
    expect(translationOf(reply({ translation: { sendFailure: VERDICT } }))).toMatchObject({
      failed: true, failureDetail: VERDICT.error,
      pending: false, completed: false, available: false, displayMode: 'original',
    });
  });

  it('withdraws the failure while a retry is pending', () => {
    const failed = reply({ translation: { sendFailure: VERDICT } });
    const retrying = translationOf(failed, { status: 'pending', message: 'Translating…' });
    expect(retrying).toMatchObject({ failed: false, pending: true });
    expect(retrying).not.toHaveProperty('failureDetail');
  });

  it('never reports a failure once a translation is available or completed', () => {
    expect(translationOf(reply({ translatedContent: '答案',
      translation: { status: 'completed', sendFailure: VERDICT } })))
      .toMatchObject({ failed: false, available: true, completed: true });
    expect(translationOf(reply({ translation: { status: 'skipped',
      skippedReason: 'already_target_language', sendFailure: VERDICT } })))
      .toMatchObject({ failed: false, completed: true });
    // A failed manual re-translation does not hide an existing translation.
    expect(translationOf(reply({ translatedContent: '答案', translation: { status: 'completed' } }),
      { status: 'failed', message: 'HTTP 429', error: 'HTTP 429' }))
      .toMatchObject({ failed: false, available: true });
  });

  it('reports a live failed task, whose cause outranks an older verdict', () => {
    expect(translationOf(reply(), { status: 'failed', message: 'HTTP 429', error: 'HTTP 429' }))
      .toMatchObject({ failed: true, failureDetail: 'HTTP 429' });
    expect(translationOf(reply({ translation: { sendFailure: VERDICT } }),
      { status: 'failed', error: 'HTTP 503' }).failureDetail).toBe('HTTP 503');
    expect(translationOf(reply(), { status: 'failed', message: 'Translation task expired' })
      .failureDetail).toBe('Translation task expired');
  });

  it('narrows the cause to plain text and never invents one', () => {
    expect(translationOf(reply({ translation: { sendFailure: { ...VERDICT, error: '' } } }))
      .failureDetail).toBe('worker_error');
    const markup = '<img src=x onerror=alert(1)>';
    expect(translationOf(reply({ translation: { sendFailure: { error: markup } } }))
      .failureDetail).toBe(markup);
    const opaque = translationOf(reply({ translation: { sendFailure: [VERDICT] } }));
    expect(opaque).toMatchObject({ failed: true });
    expect(opaque).not.toHaveProperty('failureDetail');
    // The contract's own failed status (legacy `_translateError`) is a failure too.
    expect(translationOf(reply({ translation: { status: 'failed', error: { message: 'legacy' } } })))
      .toMatchObject({ failed: true, failureDetail: 'legacy' });
  });

  it('reports no failure for a turn whose translation never failed', () => {
    for (const translation of [translationOf(reply()),
      translationOf(reply({ translation: { status: 'pending', taskId: 'task-1' } }))]) {
      expect(translation.failed).toBe(false);
      expect(translation).not.toHaveProperty('failureDetail');
    }
  });
});

describe('turn action decluttering (review action gating)', () => {
  const noTranslation = {
    completed: false,
    available: false,
    displayMode: 'original' as const,
    pending: false,
    failed: false,
  };

  it('omits review on ordinary streaming and settled assistant turns', () => {
    const state = createTurnState('ordinary-chat');
    const runningTurn = { ...reply(), turnId: 'running-reply', status: 'running' as const };
    const settledTurn = reply();
    state.turnsById[runningTurn.turnId] = runningTurn;
    state.turnsById[settledTurn.turnId] = settledTurn;
    state.laneOrder.main = [runningTurn.turnId, settledTurn.turnId];

    const vm = selectConversationViewModel(state);
    expect(vm.mainLane.turns[0].actions).toEqual([]);
    expect(vm.mainLane.turns[1].actions.map((a) => a.action)).not.toContain('review');
    expect(vm.mainLane.turns[1].actions.map((a) => a.action)).toContain('copy');
  });

  it('exposes review only when recorded review state or criteria exist on a non-background assistant turn', () => {
    expect(hasRecordedTurnReview(null)).toBe(false);
    expect(hasRecordedTurnReview({})).toBe(false);
    expect(hasRecordedTurnReview({ status: 'unconfigured', criteria: [] })).toBe(false);
    expect(hasRecordedTurnReview({ requirementsRevision: 0, decisionsRevision: 0 })).toBe(false);

    expect(hasRecordedTurnReview({ status: 'pending', criteria: [] })).toBe(true);
    expect(hasRecordedTurnReview({ status: 'accepted' })).toBe(true);
    expect(hasRecordedTurnReview({ criteria: [{ id: 'c1', text: 'Must pass' }] })).toBe(true);
    expect(hasRecordedTurnReview({ requirementsRevision: 1 })).toBe(true);

    const withReview = actionsFor(
      'assistant', 'main', null, null, noTranslation, 'completed', undefined, false, false, false,
      { status: 'pending', criteria: [{ id: 'c1' }] },
    );
    expect(withReview.map((a) => a.action)).toContain('review');

    const unconfiguredReview = actionsFor(
      'assistant', 'main', null, null, noTranslation, 'completed', undefined, false, false, false,
      { status: 'unconfigured', criteria: [] },
    );
    expect(unconfiguredReview.map((a) => a.action)).not.toContain('review');

    const humanWithReview = actionsFor(
      'human', 'main', null, null, noTranslation, 'completed', undefined, false, false, false, true,
    );
    expect(humanWithReview.map((a) => a.action)).not.toContain('review');

    const bgInjectedWithReview = actionsFor(
      'assistant', 'main', null, null, noTranslation, 'completed', undefined, false, true, false, true,
    );
    expect(bgInjectedWithReview.map((a) => a.action)).not.toContain('review');
  });
});

describe('model fallback attribution and legacy FALLBACK round detection', () => {
  it('surfaces persisted fallback metadata and activityTimeline switched block', () => {
    const state = createTurnState('conv-fallback-live');
    const turn = reply({
      model: 'deepseek-v4.1-flash-1214',
      providerId: 'opencode_go',
      fallbackFrom: 'gpt-6.3-astra',
      fallbackModel: 'deepseek-v4.1-flash-1214',
      fallbackKind: 'quota',
      fallbackReason: 'quota: You have no credits remaining.',
      activityTimeline: {
        blockId: 'activity-timeline',
        version: 1,
        entries: [{
          id: 'model-fallback:att-1:1',
          spanId: 'model-fallback:att-1:1',
          seq: 1,
          occurredAt: 1798000000000,
          kind: 'model',
          status: 'switched',
          severity: 'warning',
          count: 1,
          summary: 'Model switched: gpt-6.3-astra → deepseek-v4.1-flash-1214',
          summaryKey: 'activity.model.switched',
          summaryArgs: { from: 'gpt-6.3-astra', to: 'deepseek-v4.1-flash-1214' },
          detail: 'You have no credits remaining.',
          reasonCode: 'quota',
          action: 'fallback',
          fromModel: 'gpt-6.3-astra',
          toModel: 'deepseek-v4.1-flash-1214',
          model: 'deepseek-v4.1-flash-1214',
          providerId: 'opencode_go',
          llmRound: 0,
        }],
      },
    });
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];

    const vm = selectConversationViewModel(state).mainLane.turns[0];
    expect(vm.metadata.fallback).toEqual({
      from: 'gpt-6.3-astra',
      model: 'deepseek-v4.1-flash-1214',
      kind: 'quota',
      reason: 'quota: You have no credits remaining.',
    });
    expect(vm.metadata.fallbackInTimeline).toBe(true);
    expect(vm.blocks.some((b) => b.kind === 'activity-event'
      && b.value.status === 'switched'
      && b.value.detail === 'You have no credits remaining.')).toBe(true);
  });

  it('surfaces legacy FALLBACK-tagged turns using parent requested model without fabricating a reason', () => {
    const state = createTurnState('my0z5ldtkik5a4');
    const userTurn: TurnRecord = {
      turnId: 'turn-human',
      presentationId: 'turn-human',
      conversationId: 'my0z5ldtkik5a4',
      laneId: 'main',
      ordinal: 0,
      actor: 'human',
      kind: 'input',
      runId: '',
      status: 'completed',
      currentAttemptId: null,
      createdAt: 1000,
      updatedAt: 1000,
      projectionRevision: 1,
      settlement: {},
      projection: {
        content: 'check images',
        contextSnapshot: {
          blockId: 'turn-context',
          snapshot: { model: 'gpt-6.3-astra' },
        },
      },
    };
    const assistantTurn: TurnRecord = {
      ...reply({
        model: 'deepseek-v4.1-flash-1214',
        providerId: 'opencode_go',
        lastRoundUsage: {
          round: 12,
          tag: 'FALLBACK',
          model: 'deepseek-v4.1-flash-1214',
          resolvedModel: 'deepseek-v4.1-flash-1214',
          providerId: 'opencode_go',
        },
      }),
      parentTurnId: 'turn-human',
      ordinal: 1,
    };
    state.turnsById[userTurn.turnId] = userTurn;
    state.turnsById[assistantTurn.turnId] = assistantTurn;
    state.laneOrder.main = [userTurn.turnId, assistantTurn.turnId];

    const vm = selectConversationViewModel(state).mainLane.turns[1];
    expect(vm.metadata.fallback).toEqual({
      from: 'gpt-6.3-astra',
      model: 'deepseek-v4.1-flash-1214',
    });
    expect(vm.metadata.fallback?.reason).toBeUndefined();
    expect(vm.metadata.fallbackInTimeline).toBe(false);
  });

  it('labels the actual serving model instead of the registered projection model', () => {
    const state = createTurnState('conv-actual-model');
    const turn = reply({
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      lastRoundUsage: {
        round: 3,
        model: 'gemini-4-neon',
        resolvedModel: 'deepseek-v4.1-flash',
        providerId: 'opencode_go',
      },
    });
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];

    const vm = selectConversationViewModel(state).mainLane.turns[0];
    expect(vm.metadata.model).toBe('deepseek-v4.1-flash');
  });

  it('keeps an explicit fallback separate from the actual CLI serving model', () => {
    const state = createTurnState('conv-cli-fallback');
    const turn = reply({
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      fallbackFrom: 'gemini-4-neon',
      fallbackModel: 'muse-ember-1.1',
      fallbackKind: 'quota',
      fallbackReason: 'quota: You have no credits remaining.',
      lastRoundUsage: {
        round: 3,
        model: 'muse-ember-1.1',
        resolvedModel: 'opencode/muse-ember-1.1-free',
        providerId: 'local_cli:opencode',
        keyName: 'local_identity',
        keyTail: '',
      },
    });
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];

    const vm = selectConversationViewModel(state).mainLane.turns[0];
    expect(vm.metadata.model).toBe('opencode/muse-ember-1.1-free');
    expect(vm.metadata.fallback).toEqual({
      from: 'gemini-4-neon',
      model: 'muse-ember-1.1',
      kind: 'quota',
      reason: 'quota: You have no credits remaining.',
    });
    expect(vm.metadata.fallbackInTimeline).toBe(false);
  });

  it('does not mark ordinary R1 turns as legacy fallback', () => {
    const state = createTurnState('conv-normal');
    const turn = reply({
      model: 'gpt-6.3-astra',
      lastRoundUsage: {
        round: 1,
        tag: 'R1',
        model: 'gpt-6.3-astra',
        resolvedModel: 'gpt-6.3-astra',
        providerId: 'sub_credit_codex',
      },
    });
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];

    const vm = selectConversationViewModel(state).mainLane.turns[0];
    expect(vm.metadata.fallback).toBeUndefined();
    expect(vm.metadata.fallbackInTimeline).toBe(false);
  });
});
