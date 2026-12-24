import { describe, expect, it } from 'vitest';
import type { TransientTurnPresentation } from '../domain/transient-turn';
import { liveAttemptPresentation } from './view-model/live-turns';
import {
  configuredFallbackPhaseOffer,
  liveStatusPhase,
  presentCompactLiveActivity,
  presentConversationRateLimit,
  presentLivePhaseLabel,
} from './live-phase';
const text = (key: string, fallback: string, args?: Readonly<Record<string, string | number>>) =>
  (key ? `localized:${key}` : fallback) + (args ? JSON.stringify(args) : '');
function root(currentPhase: TransientTurnPresentation): TransientTurnPresentation {
  return { kind: 'attempt', phase: 'waiting', label: '', detail: '',
    goalProgress: { iteration: '4', role: 'worker', rootSummary: true, workers: [], currentPhase } };
}
describe('explicit 429 fallback offer', () => {
  const target = { model: 'fallback', providerId: 'provider-b', providerName: 'Provider B' };
  const turn = {
    conversationId: 'conv', turnId: 'answer', currentAttemptId: 'attempt',
    laneId: 'main', actor: 'assistant', kind: 'reply', status: 'running', projectionRevision: 9,
    projection: { origin: { initiator: 'human' } },
  };
  const direct = liveAttemptPresentation({
    phase: 'retrying', statusCode: 429, attempt: 3, model: 'primary',
    providerId: 'provider-a', dispatchMode: 'strict_model',
    detailKey: 'stream.phase.retryRateLimited', detailArgs: {
      model: 'primary', attempt: 3, reasonKey: 'stream.retryReason.rateLimited',
    },
  }, 'running');
  it('offers a different configured route for direct 429 and typed cooldown waits', () => {
    expect(configuredFallbackPhaseOffer(direct, turn, target)).toEqual({
      conversationId: 'conv', turnId: 'answer', attemptId: 'attempt', projectionRevision: 9,
      currentModel: 'primary', currentProviderId: 'provider-a', ...target,
    });
    const cooldown = liveAttemptPresentation({
      ...direct, statusCode: 0,
      detailKey: 'stream.phase.retryCooldownWait',
      detailArgs: { reasonKey: 'stream.retryReason.waitingForModel', model: 'primary' },
    }, 'running');
    expect(configuredFallbackPhaseOffer(cooldown, turn, target)?.attemptId).toBe('attempt');
  });
  it.each([
    ['missing fallback', direct, turn, null, false],
    ['same model', direct, turn, { model: 'primary' }, false],
    ['disabled', direct, turn, target, true],
    ['pool rescue', { ...direct, dispatchMode: 'pool_rescue' }, turn, target, false],
    ['missing dispatch mode', { ...direct, dispatchMode: undefined }, turn, target, false],
    ['non-main', direct, { ...turn, laneId: 'branch' }, target, false],
    ['Goal orchestration', direct, { ...turn, projection: { orchestration: { goalRunId: 'goal' } } }, target, false],
    ['delegated origin', direct, { ...turn, projection: { origin: { initiator: 'swarm' } } }, target, false],
    ['transient execution', direct, { ...turn, transientPresentation: {} }, target, false],
    ['generic retry', { ...direct, detailKey: 'stream.phase.retryGeneric', detailArgs: {} }, turn, target, false],
    ['network wait', { ...direct, detailKey: 'stream.phase.retryCooldownWait', detailArgs: { reasonKey: 'stream.retryReason.networkRecovery' } }, turn, target, false],
    ['quota wait', { ...direct, detailKey: 'stream.phase.waitingQuotaReset', detailArgs: {} }, turn, target, false],
    ['quota wait with no reset', { ...direct, detailKey: 'stream.phase.waitingQuotaRecovery', detailArgs: {} }, turn, target, false],
    ['wrong phase', { ...direct, phase: 'waiting_model' }, turn, target, false],
    ['no current model', { ...direct, model: undefined }, turn, target, false],
    ['no exact attempt', direct, { ...turn, currentAttemptId: null }, target, false],
    ['settled turn', direct, { ...turn, status: 'interrupted' }, target, false],
  ])('hides for %s', (_name, phase, current, candidate, disabled) => {
    expect(configuredFallbackPhaseOffer(phase, current, candidate, disabled)).toBeNull();
  });
});

describe('shared live phase presentation', () => {
  it('shows the persistence blockage without stale model-routing progress', () => {
    const value = liveAttemptPresentation({
      phase: 'storage_wedged',
      modelRoute: { selectedModel: 'auto', resolvedModel: 'model-a',
        role: 'worker', tier: 'standard', kind: 'role_tier' },
    }, 'running');
    expect(presentLivePhaseLabel(value, text)).toBe('localized:stream.phase.storageWedged');
  });
  it.each([
    { phase: 'waiting_model' }, { phase: 'llm_thinking' }, { phase: 'thinking_active' }, { phase: 'responding' },
    { phase: 'llm_thinking', detailKey: 'stream.phase.preparingToolCall', detailArgs: { tool: 'write_file', elapsed: 3 } },
    { phase: 'retrying' }, { phase: 'tool_exec', tools: ['read_file', 'inspect_runtime'] },
    { phase: 'worker_starting', detailKey: 'stream.phase.workerStarting' },
    { phase: 'retrying', detailKey: 'stream.phase.retryRateLimited', detailArgs: { model: 'm' } },
    { phase: 'llm_thinking', detailKey: 'stream.phase.analyzingRound', detailArgs: { round: 4 }, detail: 'English' },
    { phase: 'third_party', detail: 'Plugin progress' },
  ])('uses identical normal and Goal root copy for $phase', raw => {
    const value = liveAttemptPresentation(raw, 'running');
    expect(presentLivePhaseLabel(liveStatusPhase(root(value)), text)).toBe(presentLivePhaseLabel(value, text));
  });
  it('keeps credit exhaustion out of the transient rate-limit badge', () => {
    expect(presentConversationRateLimit({
      phase: 'retrying', detailKey: 'stream.phase.retryReason',
      detailArgs: { reasonKey: 'stream.retryReason.keyBalanceExhausted', model: 'm' },
    })).toBeNull();
    expect(presentConversationRateLimit({
      phase: 'retrying', detailKey: 'stream.phase.retryRateLimited',
      detailArgs: { model: 'm' }, attempt: 1,
    })).toEqual({ model: 'm', attempt: 1 });
  });
  it('names client-derived content streams with their own localized copy', () => {
    expect(presentLivePhaseLabel(liveAttemptPresentation({ phase: 'thinking_active' }, 'running'), text))
      .toBe('localized:stream.thinking.active');
    expect(presentLivePhaseLabel(liveAttemptPresentation({ phase: 'responding' }, 'running'), text))
      .toBe('localized:stream.phase.generatingResponse');
  });
  it('keeps tool identity and routing evidence in Goal root context', () => {
    const current = liveAttemptPresentation({ phase: 'tool_exec', tools: ['canonical_tool'], modelRoute: {
      selectedModel: 'selected', resolvedModel: 'resolved', role: 'worker', tier: 'heavy', kind: 'role_tier',
    } }, 'running');
    const label = presentLivePhaseLabel(liveStatusPhase(root(current)), text);
    expect(label).toContain('canonical_tool');
    expect(label).toContain('stream.phase.modelRouted');
    expect(label).toContain('resolved');
  });
  it('never replaces a root storage warning with a joined worker phase', () => {
    const value = { ...root(liveAttemptPresentation({ phase: 'waiting_model' }, 'running')), phase: 'storage_wedged' };
    expect(liveStatusPhase(value)).toBe(value);
    expect(presentLivePhaseLabel(liveStatusPhase(value), text)).toBe('localized:stream.phase.storageWedged');
  });
  it('keeps executor preparing/queued distinct and shows the queue on the attempt it starts', () => {
    expect(liveAttemptPresentation({}, 'pending').phase).toBe('executor_preparing');
    expect(liveAttemptPresentation({ phase: 'executor_queued' }, 'pending').phase).toBe('executor_queued');
    // The queue frame is the attempt's first recorded event, which marks it running.
    expect(liveAttemptPresentation({ phase: 'executor_queued' }, 'running').phase).toBe('executor_queued');
    expect(liveAttemptPresentation({}, 'running').phase).toBe('waiting');
  });
  it('uses model-specific waiting copy when waiting_model carries a model name', () => {
    const withModel = liveAttemptPresentation({ phase: 'waiting_model', model: 'gemini-3.8-flash' }, 'running');
    expect(presentLivePhaseLabel(withModel, text)).toBe('localized:stream.phase.waitingForModel{"model":"gemini-3.8-flash"}');
    const bare = liveAttemptPresentation({ phase: 'waiting_model' }, 'running');
    expect(presentLivePhaseLabel(bare, text)).toBe('localized:stream.phase.waitingModel');
  });
  it('formats compact live activity for active tools, retries, thinking, and model waits', () => {
    expect(presentCompactLiveActivity(null)).toBeNull();
    expect(presentCompactLiveActivity({ phase: 'tool_exec', tools: ['run_command'], model: 'gpt-5.4' })).toEqual({
      label: 'run_command',
      title: 'run_command · gpt-5.4',
    });
    expect(presentCompactLiveActivity({ phase: 'retrying', attempt: 3, detail: 'upstream timeout' })).toEqual({
      label: 'Retry #3',
      title: 'upstream timeout · #3',
    });
    expect(presentCompactLiveActivity({ phase: 'thinking_active', model: 'deepseek-v4.1-flash' })).toEqual({
      label: 'Thinking · deepseek-v4.1…',
      title: 'deepseek-v4.1-flash',
    });
    expect(presentCompactLiveActivity({ phase: 'waiting_model', model: 'gemini-3.8-flash' })).toEqual({
      label: 'gemini-3.8-flash',
      title: 'gemini-3.8-flash',
    });
  });
  it('humanizes internal coordinator tool names in runningTools phases while keeping generic tools exact', () => {
    const coord = liveAttemptPresentation({
      phase: 'tool_exec',
      detailKey: 'stream.phase.runningTools',
      detailArgs: { tools: 'review_project_work, project_memory, poll' },
    }, 'running');
    expect(presentLivePhaseLabel(coord, text)).toBe(
      'localized:stream.phase.runningTools{"tools":"localized:leadTool.reviewWork, localized:leadTool.projectMemory, localized:leadTool.pollWorkers"}',
    );
    const generic = liveAttemptPresentation({
      phase: 'tool_exec',
      detailKey: 'stream.phase.runningTools',
      detailArgs: { tools: 'read_file, run_command' },
    }, 'running');
    expect(presentLivePhaseLabel(generic, text)).toBe(
      'localized:stream.phase.runningTools{"tools":"read_file, run_command"}',
    );
  });
  it('renders supply_wait live countdowns and rate-limit chips without requiring attempt numbers', () => {
    const nowMs = 1_900_000_000_000;
    const raw = {
      phase: 'retrying',
      statusCode: 429,
      model: 'gpt-5.4',
      providerId: 'openai',
      detail: 'Waiting for gpt-5.4 rate limit recovery',
      wakeAtMs: nowMs + 15_000,
      waitMs: 15_000,
      detailArgs: { reasonKey: 'stream.retryReason.rateLimited', model: 'gpt-5.4' },
    };
    const presentation = liveAttemptPresentation(raw, 'running');
    expect(presentation.wakeAtMs).toBe(nowMs + 15_000);
    expect(presentation.waitMs).toBe(15_000);
    expect(presentLivePhaseLabel(presentation, text, nowMs)).toBe(
      'Waiting for gpt-5.4 rate limit recovery (15s)',
    );
    expect(presentConversationRateLimit(raw)).toEqual({ model: 'gpt-5.4', attempt: 0 });
    expect(presentCompactLiveActivity(raw, nowMs)).toEqual({
      label: 'Wait 15s · gpt-5.4',
      title: 'Waiting for gpt-5.4 rate limit recovery · gpt-5.4 · 15s',
    });
  });
});
