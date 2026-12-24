import { describe, expect, it } from 'vitest';
import type { TurnRecord, TurnTimingTrace } from '../../api/conversation-sync.generated';
import { presentTurnExecutionTiming, presentTurnFinish } from './turn-finish';

function interrupted(settlement: Record<string, unknown>): TurnRecord {
  return { actor: 'assistant', status: 'interrupted', settlement } as unknown as TurnRecord;
}

describe('presentTurnFinish', () => {
  it('says why a restart interruption was not resumed and keeps Continue', () => {
    const finish = presentTurnFinish(interrupted({
      outcome: 'interrupted', cause: 'server_restart',
      error: { kind: 'internal', severity: 'warning', code: 'automatic_resume_paused',
        message: 'Automatic resume is paused: restart storm: the server is in a crash loop',
        automaticResume: { state: 'paused', guard: 'restart_storm', reason: 'restart storm' } },
      resumeOptions: [{ operation: 'continue', anchor: { type: 'replay_only' } }],
    }));
    expect(finish?.label).toBe('Interrupted');
    expect(finish?.detail).toBe('Automatic resume is paused: restart storm: the server is in a crash loop');
    expect(finish?.resumeOptions?.[0]?.operation).toBe('continue');
  });

  it('labels a Worker its project lead holds as held, not interrupted, and keeps its resume', () => {
    const finish = presentTurnFinish(interrupted({
      outcome: 'interrupted', cause: 'lead_hold', error: null,
      resumeOptions: [{ operation: 'continue', anchor: { type: 'replay_only' } }],
    }));
    expect(finish?.label).toBe('Held');
    expect(finish?.tone).toBe('warning');
    expect(finish?.resumeOptions?.[0]?.operation).toBe('continue');
  });

  it('falls back to the cause when the interruption carries no explanation', () => {
    const finish = presentTurnFinish(interrupted({ outcome: 'interrupted', cause: 'server_restart', error: null }));
    expect(finish?.detail).toBe('server_restart');
  });
});

describe('presentTurnExecutionTiming', () => {
  it('returns server-monotonic full duration when taskId matches', () => {
    const trace = {
      version: 1,
      taskId: 'conversation-attempt:att-1',
      running: false,
      tEnd: 1_798_084_183_947,
      totalMs: 81_250,
      clockSource: 'server-monotonic',
      coverage: 'full',
    } as TurnTimingTrace;
    expect(presentTurnExecutionTiming(trace, 1_798_084_184_000, 'conversation-attempt:att-1')).toEqual({
      settledAtMs: 1_798_084_183_947,
      durationMs: 81_250,
    });
  });

  it('returns cross-attempt Turn duration for resumed mixed clock-domain-change traces', () => {
    const trace = {
      version: 1,
      taskId: 'conversation-attempt:att-5',
      running: false,
      tEnd: 1_798_084_183_947,
      totalMs: 4_040_429,
      clockSource: 'mixed',
      coverage: 'partial',
      coverageReason: 'clock-domain-change',
    } as TurnTimingTrace;
    expect(presentTurnExecutionTiming(trace, 1_798_084_184_000, 'conversation-attempt:att-5')).toEqual({
      settledAtMs: 1_798_084_183_947,
      durationMs: 4_040_429,
    });
  });

  it('refuses unverified partial or legacy-wall durations', () => {
    for (const trace of [
      {
        version: 1, taskId: 't1', running: false, tEnd: 2000, totalMs: 500,
        clockSource: 'legacy-wall', coverage: 'partial', coverageReason: 'clock-domain-change',
      },
      {
        version: 1, taskId: 't1', running: false, tEnd: 2000, totalMs: 500,
        clockSource: 'mixed', coverage: 'partial', coverageReason: 'clock-regression',
      },
      {
        version: 1, taskId: 't1', running: false, tEnd: 2000, totalMs: 500,
        clockSource: 'mixed', coverage: 'partial', coverageReason: 'clock-unavailable',
      },
      {
        version: 1, taskId: 't1', running: false, tEnd: 2000, totalMs: 500,
        clockSource: 'server-monotonic', coverage: 'partial',
      },
    ] as TurnTimingTrace[]) {
      expect(presentTurnExecutionTiming(trace, 3000, 't1')).toEqual({
        settledAtMs: 2000,
        durationMs: null,
      });
    }
  });
});
