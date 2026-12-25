// @vitest-environment jsdom
/** The finish footer names a failed whole-turn translation on generated turns, as text only. */
import { afterEach, describe, expect, it } from 'vitest';
import en from '../../../i18n/locales/en.json';
import zh from '../../../i18n/locales/zh.json';
import type { TurnProjection, TurnRecord } from '../../../api/conversation-sync.generated';
import { createTurnState } from '../../domain/turn-store';
import {
  selectConversationViewModel,
  type ConversationTurnViewModel,
  type TranslationActivity,
} from '../../presentation/conversation-view-model';
import { actionIcon } from './icons';
import { effectiveTurnAction, renderTurnActions, renderTurnFooter } from './turn-chrome';
import type { ClassicConversationRendererPorts } from './ports';

const CAUSE = 'Upstream rate-limit attempt budget exhausted (8/8)';
const FAILED: TurnProjection = {
  model: 'gpt-6.1-sol',
  translation: { sendFailure: { reason: 'worker_error', error: CAUSE, at: 1794450199 } },
};
const CLASSIC_FOOTER = '<span class="finish-tag preset">gpt-6.1-sol</span>';

function footerTurn(projection: TurnProjection, options: {
  actor?: TurnRecord['actor'];
  activity?: TranslationActivity;
  commandPending?: string;
} = {}): ConversationTurnViewModel {
  const actor = options.actor ?? 'assistant';
  const turn: TurnRecord = { turnId: 'reply', presentationId: 'reply',
    conversationId: 'translation-footer', laneId: 'main', ordinal: 1, actor,
    kind: actor === 'human' ? 'input' : 'reply', runId: '', status: 'completed',
    currentAttemptId: null, createdAt: 1000, updatedAt: 2000, projectionRevision: 1, settlement: {},
    projection: { content: 'The answer', segments: [{ type: 'text', blockId: 'text:terminal',
      text: 'The answer', terminal: true, deliverable: true }], ...projection } };
  const state = createTurnState(turn.conversationId);
  state.turnsById[turn.turnId] = turn;
  state.laneOrder.main = [turn.turnId];
  if (options.commandPending) state.commandPending[turn.turnId] = options.commandPending;
  const presentation = options.activity
    ? { translationActivityByTurn: new Map([[turn.turnId, options.activity]]) } : {};
  return selectConversationViewModel(state, {}, presentation).mainLane.turns[0];
}

function ports(locale: 'en' | 'zh' = 'en', classicFooter?: string): ClassicConversationRendererPorts {
  const messages: Record<string, string> = locale === 'en' ? en : zh;
  return {
    renderSafeMarkdownHtml: markdown => markdown,
    localizedText: (key, fallback) => messages[key] ?? fallback,
    ...(classicFooter === undefined ? {} : { renderTurnFooterHtml: () => classicFooter }),
  };
}

function render(turn: ConversationTurnViewModel, rendererPorts: ClassicConversationRendererPorts,
  node: HTMLElement = document.createElement('div')): HTMLElement {
  renderTurnFooter(node, turn, rendererPorts);
  return node;
}

afterEach(() => document.body.replaceChildren());

describe('translation failure footer tag', () => {
  it.each([['en', 'Translation failed'], ['zh', '翻译失败']] as const)(
    'shows the %s label with the recorded cause as its title', (locale, label) => {
      for (const classicFooter of [undefined, CLASSIC_FOOTER]) {
        const node = render(footerTurn(FAILED), ports(locale, classicFooter));
        const tag = node.querySelector<HTMLElement>('.finish-tag.translation-failed');
        expect(tag?.textContent).toBe(label);
        expect(tag?.title).toBe(CAUSE);
        expect(node.hidden).toBe(false);
      }
    });

  it('keeps the production finish bar intact and the cause inert', () => {
    const markup = '<img src=x onerror=alert(1)>';
    const node = render(footerTurn({ ...FAILED, translation: { sendFailure: { error: markup } } }),
      ports('en', CLASSIC_FOOTER));
    expect([...node.children].map(child => child.className))
      .toEqual(['finish-tag preset', 'finish-tag warn translation-failed']);
    expect(node.querySelector('img')).toBeNull();
    expect(node.querySelector<HTMLElement>('.translation-failed')?.title).toBe(markup);
  });

  it.each([undefined, CLASSIC_FOOTER])('withdraws the tag on the same node while a retry is pending (classic %s)',
    classicFooter => {
      const rendererPorts = ports('en', classicFooter);
      const node = render(footerTurn(FAILED), rendererPorts);
      expect(node.querySelector('.translation-failed')).not.toBeNull();
      render(footerTurn(FAILED, { activity: { status: 'pending', message: 'Translating…' } }),
        rendererPorts, node);
      expect(node.querySelector('.translation-failed')).toBeNull();
      if (classicFooter) expect(node.querySelector('.finish-tag.preset')).not.toBeNull();
      else expect(node.querySelector('.translation-pending')?.textContent).toBe('Translating…');
    });

  it('shows nothing once translated or while a command is pending', () => {
    const cases = [
      footerTurn({ ...FAILED, translatedContent: '答案',
        translation: { status: 'completed', sendFailure: FAILED.translation?.sendFailure } }),
      footerTurn(FAILED, { commandPending: 'resume' }),
    ];
    for (const turn of cases) {
      for (const classicFooter of [undefined, CLASSIC_FOOTER]) {
        expect(render(turn, ports('en', classicFooter)).querySelector('.translation-failed')).toBeNull();
      }
    }
  });

  it('shows an input translation failure without the reply finish bar', () => {
    for (const classicFooter of [undefined, CLASSIC_FOOTER]) {
      const node = render(footerTurn(FAILED, { actor: 'human' }),
        ports('en', classicFooter));
      const tag = node.querySelector<HTMLElement>('.finish-tag.translation-failed');
      expect(tag?.textContent).toBe('Translation failed');
      expect(tag?.title).toBe(CAUSE);
      expect(node.hidden).toBe(false);
      expect(node.querySelector('.finish-tag.preset')).toBeNull();
    }
  });

  it('keeps a human input footer hidden without a translation verdict', () => {
    expect(render(footerTurn({}, { actor: 'human' }), ports('en')).hidden).toBe(true);
  });
});

describe('turn footer serving model label', () => {
  it('shows the actual native serving model and route rather than a legacy registered projection', () => {
    const turn: TurnRecord = {
      turnId: 'reply-routed', presentationId: 'reply-routed', conversationId: 'conv-routed',
      laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', runId: '', status: 'completed',
      currentAttemptId: null, createdAt: 1000, updatedAt: 2000, projectionRevision: 1, settlement: {},
      projection: {
        content: 'The answer',
        segments: [{ type: 'text', blockId: 'text:terminal', text: 'The answer', terminal: true, deliverable: true }],
        model: 'gemini-4-neon',
        providerId: 'sub_credit_antigravity',
        routeSnapshot: {
          contract_version: 'tofu.route-snapshot/v2', legacy: true, selected_model: null,
          provider_scoped_selection: null, preferred_provider_id: 'sub_credit_antigravity',
          actual_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
          provider_id: 'sub_credit_antigravity', offering_id: '', deployment_id: '',
          connection_id: '', credential: null, wire_model_id: 'models/gemini-4-neon',
          transitions: [], degradation_reasons: ['legacy_turn_projection'], recorded_at: 0,
        },
        lastRoundUsage: {
          round: 2, model: 'gemini-4-neon', resolvedModel: 'deepseek-v4.1-flash',
          providerId: 'opencode_go', keyName: 'k_ocgo', keyTail: '1234',
        },
      },
    };
    const state = createTurnState(turn.conversationId);
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];
    const vmTurn = selectConversationViewModel(state, {}, {}).mainLane.turns[0];
    const node = document.createElement('div');
    renderTurnFooter(node, vmTurn, ports('en'));
    expect(node.querySelector('.finish-tag.model-tag')?.textContent).toBe('deepseek-v4.1-flash');
    expect(node.querySelector('.finish-tag.model-route')?.textContent).toBe('opencode_go · deepseek-v4.1-flash');
    expect(node.textContent).not.toContain('gemini-4-neon');
  });

  it('separates an explicit fallback from the actual CLI serving route', () => {
    const turn: TurnRecord = {
      turnId: 'reply-cli-routed', presentationId: 'reply-cli-routed', conversationId: 'conv-cli-routed',
      laneId: 'main', ordinal: 1, actor: 'assistant', kind: 'reply', runId: '', status: 'completed',
      currentAttemptId: null, createdAt: 1000, updatedAt: 2000, projectionRevision: 1, settlement: {},
      projection: {
        content: 'The answer',
        segments: [{ type: 'text', blockId: 'text:terminal', text: 'The answer', terminal: true, deliverable: true }],
        model: 'gemini-4-neon',
        providerId: 'sub_credit_antigravity',
        fallbackFrom: 'gemini-4-neon',
        fallbackModel: 'muse-ember-1.1',
        fallbackKind: 'quota',
        fallbackReason: 'quota: You have no credits remaining.',
        routeSnapshot: {
          contract_version: 'tofu.route-snapshot/v2', legacy: true, selected_model: null,
          provider_scoped_selection: null, preferred_provider_id: 'sub_credit_antigravity',
          actual_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
          provider_id: 'sub_credit_antigravity', offering_id: '', deployment_id: '',
          connection_id: '', credential: null, wire_model_id: 'models/gemini-4-neon',
          transitions: [], degradation_reasons: ['legacy_turn_projection'], recorded_at: 0,
        },
        lastRoundUsage: {
          round: 2, model: 'muse-ember-1.1', resolvedModel: 'opencode/muse-ember-1.1-free',
          providerId: 'local_cli:opencode', keyName: 'local_identity', keyTail: '',
        },
      },
    };
    const state = createTurnState(turn.conversationId);
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];
    const vmTurn = selectConversationViewModel(state, {}, {}).mainLane.turns[0];
    const node = document.createElement('div');
    renderTurnFooter(node, vmTurn, ports('en'));
    expect(node.querySelector('.finish-tag.model-tag')?.textContent).toBe('opencode/muse-ember-1.1-free');
    expect(node.querySelector('.finish-tag.model-route')?.textContent)
      .toBe('local_cli:opencode · opencode/muse-ember-1.1-free');
    expect(node.querySelector('.finish-tag.fallback-tag')?.textContent)
      .toBe('gemini-4-neon → muse-ember-1.1 · quota: You have no credits remaining.');
    expect(node.textContent).not.toContain('sub_credit_antigravity');
  });
});

describe('turn resume vs regenerate action chrome', () => {
  function settledTurn(resumeOptions: TurnRecord['settlement']['resumeOptions']): ConversationTurnViewModel {
    const turn: TurnRecord = {
      turnId: 'failed-reply',
      presentationId: 'failed-reply',
      conversationId: 'conv-resume-icon',
      laneId: 'main',
      ordinal: 1,
      actor: 'assistant',
      kind: 'reply',
      runId: '',
      status: 'failed',
      currentAttemptId: 'att-1',
      createdAt: 1000,
      updatedAt: 2000,
      projectionRevision: 2,
      settlement: { outcome: 'failed', resumeOptions },
      projection: { content: '', segments: [] },
    };
    const state = createTurnState(turn.conversationId);
    state.turnsById[turn.turnId] = turn;
    state.laneOrder.main = [turn.turnId];
    return selectConversationViewModel(state, {}, {}).mainLane.turns[0];
  }

  it('renders the regenerate icon when resume slot carries regenerate', () => {
    const turn = settledTurn([{ operation: 'regenerate', anchor: { type: 'turn_start' } }]);
    const node = document.createElement('div');
    renderTurnActions(node, turn, ports('zh'));
    const button = node.querySelector<HTMLButtonElement>('button[data-conversation-action="resume"]');
    expect(button?.dataset.operation).toBe('regenerate');
    expect(effectiveTurnAction({ action: 'resume', operation: 'regenerate' })).toBe('regenerate');
    const renderedPaths = [...(button?.querySelectorAll('svg path') ?? [])].map(p => p.getAttribute('d'));
    const regenPaths = [...(actionIcon(document, 'regenerate')?.querySelectorAll('path') ?? [])].map(p => p.getAttribute('d'));
    expect(renderedPaths).toEqual(regenPaths);
    expect(button?.getAttribute('aria-label')).toBe('Regenerate');
  });

  it('renders the resume play icon when resume slot carries continue or checkpoint_resume', () => {
    for (const operation of ['continue', 'checkpoint_resume'] as const) {
      const turn = settledTurn([
        { operation, anchor: {} },
        { operation: 'regenerate', anchor: { type: 'turn_start' } },
      ]);
      const node = document.createElement('div');
      renderTurnActions(node, turn, ports('zh'));
      const button = node.querySelector<HTMLButtonElement>('button[data-conversation-action="resume"]');
      expect(button?.dataset.operation).toBe(operation);
      const renderedPaths = [...(button?.querySelectorAll('svg path') ?? [])].map(p => p.getAttribute('d'));
      const resumePaths = [...(actionIcon(document, 'resume')?.querySelectorAll('path') ?? [])].map(p => p.getAttribute('d'));
      expect(renderedPaths).toEqual(resumePaths);
    }
  });
});
