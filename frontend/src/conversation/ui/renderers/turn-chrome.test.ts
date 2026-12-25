// @vitest-environment jsdom
/** The finish footer names a failed whole-turn translation on generated turns, as text only. */
import { afterEach, describe, expect, it, vi } from 'vitest';
import en from '../../../i18n/locales/en.json';
import zh from '../../../i18n/locales/zh.json';
import type { TurnProjection, TurnRecord } from '../../../api/conversation-sync.generated';
import { createTurnState } from '../../domain/turn-store';
import { createErrorEnvelopePresentation } from '../../../error-presentation';
import { escapeHtml } from '../../../html-safety';
import { normalizeTokenUsage } from '../../../token-usage';
import {
  selectConversationViewModel,
  type ConversationTurnViewModel,
  type TranslationActivity,
} from '../../presentation/conversation-view-model';
import {
  presentTurnReasoningMapping,
  resolveTurnServingRoute,
} from '../../presentation/turn-serving-route';
import { actionIcon } from './icons';
import { effectiveTurnAction, renderTurnActions, renderTurnFooter } from './turn-chrome';
import type { ClassicConversationRendererPorts } from './ports';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: 'utf8'): string;
}>('node:fs');
const { dirname, join } = await vi.importActual<{
  dirname(path: string): string;
  join(...parts: string[]): string;
}>('node:path');
const { fileURLToPath } = await vi.importActual<{
  fileURLToPath(url: string): string;
}>('node:url');
const vm = await vi.importActual<{
  createContext(sandbox: Record<string, unknown>): Record<string, unknown>;
  runInContext(code: string, context: Record<string, unknown>): unknown;
}>('node:vm');

type TestLocale = 'en' | 'zh';
const TEST_ROOT = join(dirname(fileURLToPath(import.meta.url)), '../../..');

function messageFor(
  locale: TestLocale,
  key: string,
  fallback: string,
  values?: Readonly<Record<string, unknown>>,
): string {
  const messages = (locale === 'zh' ? zh : en) as Record<string, string>;
  const template = messages[key] ?? fallback;
  if (!values) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (token, name: string) => (
    Object.prototype.hasOwnProperty.call(values, name) ? String(values[name] ?? '') : token));
}

function finishInfoFor(locale: TestLocale): (msg: Record<string, unknown>, turnId?: string) => string {
  const translate = (key: string, fallback = key, values?: Readonly<Record<string, unknown>>) =>
    messageFor(locale, key, fallback, values);
  const sandbox: Record<string, unknown> = {
    console,
    Date,
    Math,
    JSON,
    Object,
    Array,
    Map,
    Set,
    WeakMap,
    Number,
    String,
    Boolean,
    RegExp,
    Error,
    runtimeScope: Object.create(null),
    document: { getElementById: () => null, querySelectorAll: () => [] },
    window: undefined,
    t: (key: string, params?: Readonly<Record<string, unknown>>) => translate(key, key, params),
    Icon: () => '<svg/>',
    escapeHtml,
    normalizeTokenUsage,
    presentTurnReasoningMapping,
    resolveTurnServingRoute,
    calcCostCny: () => null,
    _modelBrand: () => 'gemini',
    _brandSvg: () => '<svg class="brand"/>',
    _providerDisplayName: (id: string) => id,
    fallbackCauseParts: createErrorEnvelopePresentation({
      translate: ((key: string, params?: Readonly<Record<string, unknown>>) =>
        translate(key, key, params)) as never,
    }).fallbackCauseParts,
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(readFileSync(
    join(TEST_ROOT, 'runtime/sections/ui/finish_info.js'), 'utf8',
  ), sandbox);
  return sandbox.renderFinishInfo as (msg: Record<string, unknown>, turnId?: string) => string;
}

function legacyRouteSnapshot(model: string, providerId: string) {
  return {
    contract_version: 'tofu.route-snapshot/v2' as const, legacy: true, selected_model: null,
    provider_scoped_selection: null, preferred_provider_id: providerId,
    actual_model: { creator_id: 'google', model_id: model },
    provider_id: providerId, offering_id: '', deployment_id: '', connection_id: '',
    credential: null, wire_model_id: `models/${model}`, transitions: [],
    degradation_reasons: ['legacy_turn_projection'], recorded_at: 0,
  };
}

/** Mirror `conversation_turn_store.renderTurnFooterHtml`: the production
 *  ClassicConversationRendererPorts path delegating to finish_info.js. */
function renderTurnFooterHtml(
  turn: ConversationTurnViewModel,
  renderFinishInfo: (msg: Record<string, unknown>, turnId?: string) => string,
): string {
  if (turn.actor === 'human'
      || !['completed', 'interrupted', 'truncated', 'failed'].includes(turn.status)) {
    return '';
  }
  const finishProjection: Record<string, unknown> = {
    ...turn.source.projection,
    _conversationId: turn.source.conversationId,
    _turnStatus: turn.status,
    _turnSettlement: turn.source.settlement || {},
    _turnUpdatedAt: Number(turn.source.updatedAt) || 0,
    _commandPending: turn.commandPending || null,
    waitingOn: turn.source.projection.waitingOn,
  };
  if (turn.metadata.fallbackInTimeline) {
    delete finishProjection.fallbackModel;
    delete finishProjection.fallbackFrom;
    delete finishProjection.fallbackReason;
    delete finishProjection.fallbackKind;
  } else if (!finishProjection.fallbackModel && turn.metadata.fallback?.model) {
    finishProjection.fallbackModel = turn.metadata.fallback.model;
    if (turn.metadata.fallback.from) {
      finishProjection.fallbackFrom = turn.metadata.fallback.from;
    }
    if (turn.metadata.fallback.reason) {
      finishProjection.fallbackReason = turn.metadata.fallback.reason;
    }
    if (turn.metadata.fallback.kind) {
      finishProjection.fallbackKind = turn.metadata.fallback.kind;
    }
  }
  const html = renderFinishInfo(finishProjection, turn.turnId);
  if (!html) return '';
  const holder = document.createElement('div');
  holder.innerHTML = html;
  const finish = holder.firstElementChild;
  return finish?.classList.contains('message-finish') ? finish.innerHTML : html;
}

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

function ports(locale: TestLocale = 'en', classicFooter?: string): ClassicConversationRendererPorts {
  return {
    renderSafeMarkdownHtml: markdown => markdown,
    localizedText: (key, fallback, values) => messageFor(locale, key, fallback, values),
    ...(classicFooter === undefined ? {} : { renderTurnFooterHtml: () => classicFooter }),
  };
}

function productionPorts(locale: TestLocale): ClassicConversationRendererPorts {
  const renderFinishInfo = finishInfoFor(locale);
  return {
    ...ports(locale),
    renderTurnFooterHtml: turn => renderTurnFooterHtml(turn, renderFinishInfo),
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

describe('production finish_info footer route and fallback', () => {
  it.each(['en', 'zh'] as const)('shows the actual native serving model through renderTurnFooterHtml (%s)', locale => {
    const turn = footerTurn({
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      routeSnapshot: legacyRouteSnapshot('gemini-4-neon', 'sub_credit_antigravity'),
      lastRoundUsage: {
        round: 2, model: 'gemini-4-neon', resolvedModel: 'deepseek-v4.1-flash',
        providerId: 'opencode_go', keyName: 'k_ocgo', keyTail: '1234',
      },
    });
    const node = render(turn, productionPorts(locale));
    const modelTag = node.querySelector<HTMLElement>('.finish-tag.preset')!;
    expect(modelTag).not.toBeNull();
    expect(modelTag.textContent?.trim()).toBe('deepseek-v4.1-flash');
    expect(modelTag.title).toContain('Model: deepseek-v4.1-flash');
    const routeTag = node.querySelector<HTMLElement>('.finish-tag.route')!;
    expect(routeTag).not.toBeNull();
    expect(routeTag.textContent?.trim()).toBe('opencode_go · ••1234');
    expect(routeTag.title).toContain('Actual model: deepseek-v4.1-flash');
    expect(node.querySelector('.finish-tag.model-tag')).toBeNull();
    expect(node.querySelector('.finish-tag.model-route')).toBeNull();
    expect(modelTag.textContent).not.toContain('gemini-4-neon');
    expect(routeTag.textContent).not.toContain('sub_credit_antigravity');
  });

  it.each([
    ['en', {
      fallbackTag: 'Fallback', kind: 'Quota exhausted',
      tip: 'Original model gemini-4-neon failed, fell back to muse-ember-1.1',
      reason: 'Reason: You have no credits remaining.',
    }],
    ['zh', {
      fallbackTag: '回退', kind: '配额耗尽',
      tip: '原模型 gemini-4-neon 失败，已回退到 muse-ember-1.1',
      reason: '失败原因 / Reason: You have no credits remaining.',
    }],
  ] as const)('separates an explicit fallback from the actual CLI route through renderTurnFooterHtml (%s)',
    (locale, expected) => {
      const turn = footerTurn({
        model: 'gemini-4-neon',
        providerId: 'sub_credit_antigravity',
        fallbackFrom: 'gemini-4-neon',
        fallbackModel: 'muse-ember-1.1',
        fallbackKind: 'quota',
        fallbackReason: 'quota: You have no credits remaining.',
        routeSnapshot: legacyRouteSnapshot('gemini-4-neon', 'sub_credit_antigravity'),
        lastRoundUsage: {
          round: 2, model: 'muse-ember-1.1', resolvedModel: 'opencode/muse-ember-1.1-free',
          providerId: 'local_cli:opencode', keyName: 'local_identity', keyTail: '',
        },
      });
      const node = render(turn, productionPorts(locale));
      const modelTag = node.querySelector<HTMLElement>('.finish-tag.preset')!;
      expect(modelTag.textContent?.trim()).toBe('opencode/muse-ember-1.1-free');
      expect(modelTag.title).toContain('Model: opencode/muse-ember-1.1-free');
      const routeTag = node.querySelector<HTMLElement>('.finish-tag.route')!;
      expect(routeTag.textContent?.trim()).toBe('local_cli:opencode · local_identity');
      expect(routeTag.title).toContain('Provider: local_cli:opencode');
      expect(routeTag.title).toContain('Actual model: opencode/muse-ember-1.1-free');
      const fallbackTag = [...node.querySelectorAll<HTMLElement>('.finish-tag.warn')]
        .find(tag => !tag.classList.contains('fb-cause'))!;
      expect(fallbackTag.textContent?.trim()).toBe(`${expected.fallbackTag} → muse-ember-1.1`);
      expect(fallbackTag.title).toContain(expected.tip);
      expect(fallbackTag.title).toContain(expected.reason);
      expect(node.querySelector('.fb-cause-kind')?.textContent).toBe(expected.kind);
      expect(node.querySelector('.fb-cause-detail')?.textContent).toBe('You have no credits remaining.');
      expect(node.querySelector('.finish-tag.model-tag')).toBeNull();
      expect(node.querySelector('.finish-tag.model-route')).toBeNull();
      expect(modelTag.textContent).not.toContain('gemini-4-neon');
      expect(routeTag.textContent).not.toContain('sub_credit_antigravity');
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
