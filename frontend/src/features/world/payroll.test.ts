import { describe, expect, it } from 'vitest';
import {
  departmentForTeam,
  formatTokenCompact,
  formatWageCny,
  indexPayroll,
  payrollIncreases,
  shiftIsoDate,
  wageTier,
  type OfficePayroll,
} from './payroll';

const SAMPLE: OfficePayroll = {
  contract: 'tofu.office-payroll/v1',
  date: '2026-12-13',
  usdToCny: 7.24,
  partial: false,
  company: {
    costCny: 15.6,
    costUsd: 2.1547,
    cacheSavingsCny: 4.8,
    cacheSavingsUsd: 0.663,
    inputTokens: 120_000,
    outputTokens: 32_000,
    cacheReadTokens: 640_000,
    cacheWriteTokens: 40_000,
    thinkingTokens: 12_000,
    totalTokens: 832_000,
    cacheHitRate: 0.8,
    turns: 18,
    apiRounds: 42,
    activeConversations: 3,
  },
  departments: [
    {
      key: '/workspace/tofu/',
      kind: 'project',
      coordinatorId: 'lead-tofu',
      costCny: 12.4,
      costUsd: 1.7127,
      cacheSavingsCny: 4.1,
      cacheSavingsUsd: 0.5663,
      inputTokens: 90_000,
      outputTokens: 25_000,
      cacheReadTokens: 560_000,
      cacheWriteTokens: 30_000,
      thinkingTokens: 10_000,
      totalTokens: 705_000,
      cacheHitRate: 0.8235,
      turns: 14,
      apiRounds: 34,
      staffCount: 2,
      primaryModel: 'claude-sonnet-4-5',
      models: [{ model: 'claude-sonnet-4-5', costCny: 12.4, costUsd: 1.7127, tokens: 705_000, rounds: 34 }],
      staff: [
        {
          conversationId: 'lead-tofu', title: 'ToFu Lead', isLead: true, costCny: 8.2, costUsd: 1.1326,
          cacheSavingsCny: 3.0, inputTokens: 60_000, outputTokens: 15_000, cacheReadTokens: 400_000,
          cacheWriteTokens: 20_000, thinkingTokens: 6_000, totalTokens: 495_000, turns: 8, apiRounds: 20,
          primaryModel: 'claude-sonnet-4-5',
        },
        {
          conversationId: 'worker-1', title: '[PERF] Canvas', isLead: false, costCny: 4.2, costUsd: 0.5801,
          cacheSavingsCny: 1.1, inputTokens: 30_000, outputTokens: 10_000, cacheReadTokens: 160_000,
          cacheWriteTokens: 10_000, thinkingTokens: 4_000, totalTokens: 210_000, turns: 6, apiRounds: 14,
          primaryModel: 'claude-sonnet-4-5',
        },
      ],
    },
    {
      key: '__personal__',
      kind: 'personal',
      coordinatorId: null,
      costCny: 3.2,
      costUsd: 0.442,
      cacheSavingsCny: 0.7,
      cacheSavingsUsd: 0.0967,
      inputTokens: 30_000,
      outputTokens: 7_000,
      cacheReadTokens: 80_000,
      cacheWriteTokens: 10_000,
      thinkingTokens: 2_000,
      totalTokens: 127_000,
      cacheHitRate: 0.6667,
      turns: 4,
      apiRounds: 8,
      staffCount: 1,
      primaryModel: 'gpt-5',
      models: [{ model: 'gpt-5', costCny: 3.2, costUsd: 0.442, tokens: 127_000, rounds: 8 }],
      staff: [
        {
          conversationId: 'chat-personal', title: 'Direct chat', isLead: false, costCny: 3.2, costUsd: 0.442,
          cacheSavingsCny: 0.7, inputTokens: 30_000, outputTokens: 7_000, cacheReadTokens: 80_000,
          cacheWriteTokens: 10_000, thinkingTokens: 2_000, totalTokens: 127_000, turns: 4, apiRounds: 8,
          primaryModel: 'gpt-5',
        },
      ],
    },
  ],
};

describe('office payroll projection', () => {
  it('maps real daily spend into logarithmic visual desk tiers', () => {
    expect([wageTier(0), wageTier(-1), wageTier(0.4), wageTier(1), wageTier(9.99), wageTier(10), wageTier(50)]).toEqual([0, 0, 1, 2, 2, 3, 4]);
  });

  it('formats compact and full CNY wages and token counts', () => {
    expect(formatWageCny(0, true)).toBe('');
    expect(formatWageCny(0.004, true)).toBe('¥<0.01');
    expect(formatWageCny(3.456, true)).toBe('¥3.46');
    expect(formatWageCny(12.44, true)).toBe('¥12.4');
    expect(formatWageCny(128.4, true)).toBe('¥128');
    expect(formatWageCny(12.4)).toBe('¥12.40');
    expect(formatTokenCompact(832_000)).toBe('832k');
    expect(formatTokenCompact(1_450_000)).toBe('1.5M');
  });

  it('indexes departments by normalized path and coordinator id and detects real wage deltas', () => {
    const first = indexPayroll(SAMPLE)!;
    expect(departmentForTeam(first, '/workspace/tofu', 'lead-tofu', 'project')?.costCny).toBe(12.4);
    expect(first.byPerson.get('worker-1')?.costCny).toBe(4.2);
    expect(first.personal?.costCny).toBe(3.2);

    const updated: OfficePayroll = {
      ...SAMPLE,
      departments: [
        {
          ...SAMPLE.departments[0],
          staff: [
            SAMPLE.departments[0].staff[0],
            { ...SAMPLE.departments[0].staff[1], costCny: 4.85 },
          ],
        },
        SAMPLE.departments[1],
      ],
    };
    const second = indexPayroll(updated)!;
    expect(payrollIncreases(first, second)).toEqual([{ conversationId: 'worker-1', deltaCny: 0.65 }]);
    expect(payrollIncreases(first, indexPayroll({ ...updated, date: '2026-12-14' }))).toEqual([]);
  });

  it('shifts ISO calendar dates cleanly across month and year boundaries', () => {
    expect(shiftIsoDate('2026-01-01', -1)).toBe('2025-12-31');
    expect(shiftIsoDate('2026-02-28', 1)).toBe('2026-03-01');
  });
});
