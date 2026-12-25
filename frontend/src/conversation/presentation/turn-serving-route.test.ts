import { describe, expect, it, vi } from 'vitest';
import { createErrorEnvelopePresentation } from '../../error-presentation';
import { escapeHtml } from '../../html-safety';
import { normalizeTokenUsage } from '../../token-usage';
import {
  presentTurnReasoningMapping,
  resolveTurnServingRoute,
  stripModelTransportPrefix,
} from './turn-serving-route';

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

const REPO_ROOT = join(dirname(fileURLToPath(import.meta.url)), '../../../..');

/** Load the production retained-footer renderer with its real fallback cause
 *  formatting owner, as the composed app runtime provides it. */
function renderFinishInfoHtml(): (msg: Record<string, unknown>) => string {
  const finishInfoSource = readFileSync(
    join(REPO_ROOT, 'frontend/src/runtime/sections/ui/finish_info.js'),
    'utf8',
  );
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
    t: (key: string) => key,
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
      translate: ((key: string) => key) as never,
    }).fallbackCauseParts,
  };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(finishInfoSource, sandbox);
  return sandbox.renderFinishInfo as (msg: Record<string, unknown>) => string;
}

function legacyRouteSnapshot(model: string, providerId: string) {
  return {
    contract_version: 'tofu.route-snapshot/v2', legacy: true, selected_model: null,
    provider_scoped_selection: null, preferred_provider_id: providerId,
    actual_model: { creator_id: 'legacy', model_id: model },
    provider_id: providerId, offering_id: '', deployment_id: '', connection_id: '',
    credential: null, wire_model_id: model, transitions: [],
    degradation_reasons: ['legacy_turn_projection'], recorded_at: 0,
  };
}

describe('stripModelTransportPrefix', () => {
  it('strips Google models/ transport namespace while keeping vendor prefixes intact', () => {
    expect(stripModelTransportPrefix('models/gemini-3.5-flash-lite')).toBe('gemini-3.5-flash-lite');
    expect(stripModelTransportPrefix('MODELS/gemini-4-neon')).toBe('gemini-4-neon');
    expect(stripModelTransportPrefix('aws.claude-opus-4.8')).toBe('aws.claude-opus-4.8');
    expect(stripModelTransportPrefix('vertex.claude-opus-4.6')).toBe('vertex.claude-opus-4.6');
    expect(stripModelTransportPrefix('openai/gpt-6.3-astra')).toBe('openai/gpt-6.3-astra');
    expect(stripModelTransportPrefix('models/')).toBe('models/');
  });
});

describe('resolveTurnServingRoute', () => {
  it('strips models/ from display model while preserving exact wireModel for route diagnostics', () => {
    const fromLastRound = resolveTurnServingRoute({
      model: 'gemini-3.5-flash-lite',
      providerId: 'sub_credit_antigravity',
      lastRoundUsage: {
        model: 'gemini-3.5-flash-lite',
        resolvedModel: 'models/gemini-3.5-flash-lite',
        providerId: 'sub_credit_antigravity',
        keyName: 'cred_95322c8b435cc8783eff664cd0ca5eef',
        keyTail: 'T11A',
      },
    });
    expect(fromLastRound.model).toBe('gemini-3.5-flash-lite');
    expect(fromLastRound.wireModel).toBe('models/gemini-3.5-flash-lite');
    expect(fromLastRound.logicalModel).toBe('gemini-3.5-flash-lite');
    expect(fromLastRound.brandModel).toBe('gemini-3.5-flash-lite');

    const fromSnapshot = resolveTurnServingRoute({
      routeSnapshot: {
        wire_model_id: 'models/gemini-4-neon',
        provider_id: 'sub_credit_antigravity',
        selected_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
        actual_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
      },
    });
    expect(fromSnapshot.model).toBe('gemini-4-neon');
    expect(fromSnapshot.wireModel).toBe('models/gemini-4-neon');
    expect(fromSnapshot.brandModel).toBe('gemini-4-neon');
  });

  it('uses the native serving route over a legacy projection snapshot and keeps registered identity distinct', () => {
    const route = resolveTurnServingRoute({
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      routeSnapshot: {
        legacy: true,
        wire_model_id: 'models/gemini-4-neon',
        provider_id: 'sub_credit_antigravity',
        actual_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
        selected_model: null,
      },
      lastRoundUsage: {
        model: 'deepseek-v4.1-flash-1214',
        resolvedModel: 'deepseek-v4.1-flash',
        providerId: 'opencode_go',
        keyName: 'k_ocgo',
        keyTail: '1234',
      },
    });
    expect(route.model).toBe('deepseek-v4.1-flash');
    expect(route.wireModel).toBe('deepseek-v4.1-flash');
    expect(route.logicalModel).toBe('deepseek-v4.1-flash-1214');
    expect(route.brandModel).toBe('deepseek-v4.1-flash');
    expect(route.providerId).toBe('opencode_go');
    expect(route.keyName).toBe('k_ocgo');
    expect(route.source).toBe('last-round');
  });

  it('distinguishes a registered Neon selection from the actual native DeepSeek serving model', () => {
    const route = resolveTurnServingRoute({
      routeSnapshot: {
        wire_model_id: 'deepseek-v4.1-flash',
        provider_id: 'opencode_go',
        selected_model: { creator_id: 'google', model_id: 'gemini-4-neon' },
        actual_model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' },
      },
    });
    expect(route.model).toBe('deepseek-v4.1-flash');
    expect(route.logicalModel).toBe('gemini-4-neon');
    expect(route.brandModel).toBe('deepseek-v4.1-flash');
    expect(route.providerId).toBe('opencode_go');
    expect(route.source).toBe('route-snapshot');
  });

  it('reports the actual local CLI route over a legacy projection snapshot', () => {
    const route = resolveTurnServingRoute({
      model: 'muse-ember-1.1',
      providerId: 'sub_credit_antigravity',
      routeSnapshot: {
        legacy: true,
        wire_model_id: 'muse-ember-1.1',
        provider_id: 'sub_credit_antigravity',
        actual_model: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
        selected_model: null,
      },
      lastRoundUsage: {
        model: 'muse-ember-1.1',
        resolvedModel: 'opencode/muse-ember-1.1-free',
        providerId: 'local_cli:opencode',
        keyName: 'local_identity',
        keyTail: '',
      },
    });
    expect(route.model).toBe('opencode/muse-ember-1.1-free');
    expect(route.wireModel).toBe('opencode/muse-ember-1.1-free');
    expect(route.logicalModel).toBe('muse-ember-1.1');
    expect(route.brandModel).toBe('opencode/muse-ember-1.1-free');
    expect(route.providerId).toBe('local_cli:opencode');
    expect(route.source).toBe('last-round');
  });

  it('treats a synthesized legacy snapshot alone as projection evidence rather than a served route', () => {
    const route = resolveTurnServingRoute({
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      routeSnapshot: {
        legacy: true,
        selected_model: null,
        actual_model: { creator_id: 'legacy', model_id: 'gemini-4-neon' },
        wire_model_id: 'gemini-4-neon',
        provider_id: 'sub_credit_antigravity',
      },
    });
    expect(route.model).toBe('gemini-4-neon');
    expect(route.source).toBe('projection');
  });

  it('renders finish-tag preset without models/ prefix while preserving raw wire id in route tooltip', () => {
    const renderFinishInfo = renderFinishInfoHtml();

    const html = renderFinishInfo({
      _turnStatus: 'completed',
      thinkingDepth: 'medium',
      _verification: { status: 'verified' },
      model: 'gemini-3.5-flash-lite',
      providerId: 'sub_credit_antigravity',
      lastRoundUsage: {
        model: 'gemini-3.5-flash-lite',
        resolvedModel: 'models/gemini-3.5-flash-lite',
        providerId: 'sub_credit_antigravity',
        keyName: 'cred_95322c8b435cc8783eff664cd0ca5eef',
        keyTail: 'T11A',
      },
      usage: { prompt_tokens: 1000, completion_tokens: 100, total_tokens: 1100 },
    });

    expect(html).not.toContain('finish-tag verify-');
    expect(html).toContain('title="Model: gemini-3.5-flash-lite"');
    expect(html).toContain('<svg class="brand"/> gemini-3.5-flash-lite</span>');
    expect(html).not.toContain('title="Model: models/gemini-3.5-flash-lite"');
    expect(html).not.toContain('> models/gemini-3.5-flash-lite<');
    expect(html).toContain('Actual model: models/gemini-3.5-flash-lite');
  });

  it('shows the actual native route over a legacy snapshot in the production finish_info footer', () => {
    const html = renderFinishInfoHtml()({
      _turnStatus: 'completed',
      model: 'gemini-4-neon',
      providerId: 'sub_credit_antigravity',
      routeSnapshot: legacyRouteSnapshot('gemini-4-neon', 'sub_credit_antigravity'),
      lastRoundUsage: {
        round: 2, model: 'gemini-4-neon', resolvedModel: 'deepseek-v4.1-flash',
        providerId: 'opencode_go', keyName: 'k_ocgo', keyTail: '1234',
      },
      usage: { prompt_tokens: 1000, completion_tokens: 100, total_tokens: 1100 },
    });

    expect(html).toContain('title="Model: deepseek-v4.1-flash"');
    expect(html).toContain('<span class="finish-tag preset"');
    expect(html).toContain('<span class="finish-tag route"');
    expect(html).toContain('opencode_go');
    expect(html).toContain('••1234');
    expect(html).toContain('Actual model: deepseek-v4.1-flash');
    expect(html).not.toContain('gemini-4-neon');
    expect(html).not.toContain('sub_credit_antigravity');
  });

  it('keeps the explicit fallback separate from the actual CLI route in the production finish_info footer', () => {
    const html = renderFinishInfoHtml()({
      _turnStatus: 'completed',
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
      usage: { prompt_tokens: 1000, completion_tokens: 100, total_tokens: 1100 },
    });

    expect(html).toContain('title="Model: opencode/muse-ember-1.1-free"');
    expect(html).toContain('Provider: local_cli:opencode');
    expect(html).toContain('Actual model: opencode/muse-ember-1.1-free');
    expect(html).toContain('finishInfo.fallbackTag');
    expect(html).toContain('→ muse-ember-1.1');
    expect(html).toContain('class="finish-tag warn fb-cause"');
    expect(html).toContain('Quota exhausted');
    expect(html).toContain('You have no credits remaining.');
    expect(html).not.toContain('gemini-4-neon');
    expect(html).not.toContain('sub_credit_antigravity');
  });
});
