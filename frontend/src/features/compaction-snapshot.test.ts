// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import zhLocale from '../i18n/locales/zh.json';
import enLocale from '../i18n/locales/en.json';
import {
  buildCompactionPlainExplanation,
  CANONICAL_COMPACTION_REASON_CODES,
  computeCompactionTokenImpact,
  computeSnapshotTokenComposition,
  isSyntheticCompactionArchiveId,
  isUnmeasuredCompactionCountKind,
  describeCompactionMessageRole,
  describeCompactionPhase,
  describeCompactionReason,
  describeCompactionRouteReason,
  describeCompactionStatus,
  describeCompactionStrategy,
  extractSnapshotSections,
  formatCompactionTimestamp,
  normalizeCompactionReasonCode,
  stripHandoffEnvelope,
  summarizeToolArguments,
  type CompactionTranslate,
} from './compaction-snapshot';
import {
  adaptFallbackTranslator as coreAdaptFallbackTranslator,
  computeCompactionTokenImpact as coreComputeCompactionTokenImpact,
  describeCompactionReason as coreDescribeCompactionReason,
  describeCompactionStatus as coreDescribeCompactionStatus,
  formatTokenCompact as coreFormatTokenCompact,
  REASON_CATALOG,
} from './compaction-snapshot-core';
import {
  adaptFallbackTranslator as summaryAdaptFallbackTranslator,
  computeCompactionTokenImpact as summaryComputeCompactionTokenImpact,
  describeCompactionReason as summaryDescribeCompactionReason,
  describeCompactionStatus as summaryDescribeCompactionStatus,
  formatTokenCompact as summaryFormatTokenCompact,
} from './compaction-snapshot-summary';
import { renderCompactionBlock } from '../conversation/ui/renderers/compaction-block';
import type { ClassicConversationRendererPorts } from '../conversation/ui/renderers/ports';
import type { ConversationBlockViewModel } from '../conversation/presentation/conversation-view-model';

const LOCALES: Readonly<Record<'zh' | 'en', Readonly<Record<string, string>>>> = {
  zh: zhLocale,
  en: enLocale,
};

function loadLocaleTranslator(lang: 'zh' | 'en'): CompactionTranslate {
  const catalog = LOCALES[lang];
  return (key, params) => {
    const raw = catalog[key];
    if (!raw) return key;
    if (!params) return raw;
    return raw.replace(/\{(\w+)\}/g, (match, name: string) => (
      Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : match
    ));
  };
}

const SNAKE_CASE_TOKEN = /\b[a-z]+_[a-z0-9_]+\b/;

describe('canonical compaction localization & presentation authority', () => {
  const tZh = loadLocaleTranslator('zh');
  const tEn = loadLocaleTranslator('en');

  it('translates 100% of canonical reason codes to plain language in zh and en without raw snake_case leaks', () => {
    expect(CANONICAL_COMPACTION_REASON_CODES.length).toBeGreaterThanOrEqual(48);
    for (const code of CANONICAL_COMPACTION_REASON_CODES) {
      for (const [lang, tr] of [['zh', tZh], ['en', tEn]] as const) {
        const info = describeCompactionReason({ receipt: { reasonCode: code } }, tr);
        expect(info.code, `${lang}:${code}`).toBe(code);
        expect(info.title.length, `${lang}:${code} title`).toBeGreaterThan(1);
        expect(info.description.length, `${lang}:${code} desc`).toBeGreaterThan(6);
        expect(/\bcompaction\.[a-z]/.test(info.title), `${lang}:${code} leaked key`).toBe(false);
        expect(/\bcompaction\.[a-z]/.test(info.description), `${lang}:${code} leaked key`).toBe(false);
        expect(SNAKE_CASE_TOKEN.test(info.title), `${lang}:${code} snake_case in title: ${info.title}`).toBe(false);
        expect(SNAKE_CASE_TOKEN.test(info.description), `${lang}:${code} snake_case in desc: ${info.description}`).toBe(false);
      }
    }
  });

  it('normalizes legacy triggers, aliases, and English diagnostic prose into closed-taxonomy codes', () => {
    expect(normalizeCompactionReasonCode('window')).toBe('window_threshold');
    expect(normalizeCompactionReasonCode('working_set')).toBe('working_set_budget');
    expect(normalizeCompactionReasonCode('reactive')).toBe('reactive_overflow');
    expect(normalizeCompactionReasonCode('unified_ledger')).toBe('episode_seal');
    expect(normalizeCompactionReasonCode('deterministic_fallback')).toBe('fallback_seal');
    expect(normalizeCompactionReasonCode('pairing_safe_head_truncate')).toBe('deterministic_recovery');
    expect(normalizeCompactionReasonCode('estimated input crossed 90% window threshold')).toBe('window_threshold');
    expect(normalizeCompactionReasonCode('skipped due to warm-cache rewrite cost')).toBe('cache_negative');
    expect(normalizeCompactionReasonCode('below minimum reduction target')).toBe('low_yield');
    expect(normalizeCompactionReasonCode('pricing unverified for model')).toBe('pricing_unverified');
    expect(normalizeCompactionReasonCode('no foldable older span')).toBe('nothing_foldable');
    expect(normalizeCompactionReasonCode('execution batch is still open')).toBe('open_tool_batch');
    expect(normalizeCompactionReasonCode('prompt too long for model')).toBe('reactive_overflow');
  });

  it('degrades unknown future backend codes to plain localized copy while preserving rawCode for technical details', () => {
    const info = describeCompactionReason({
      trigger: 'future_quantum_compaction_v9',
      reason: 'quantum_rebalancer_alpha_42',
    }, tZh);
    expect(info.code).toBe('unknown');
    expect(info.isKnown).toBe(false);
    expect(info.rawCode).toBe('future_quantum_compaction_v9');
    expect(info.rawDetail).toBe('quantum_rebalancer_alpha_42');
    expect(info.title).toBe('上下文自动整理');
    expect(info.title).not.toContain('quantum');
    expect(info.description).not.toContain('quantum');
  });

  it('describes status pills, strategies, layers, phases, route reasons, and message roles cleanly', () => {
    expect(describeCompactionStatus({ resultStatus: 'completed' }, tZh)).toMatchObject({ tone: 'compacted', label: '已压缩' });
    expect(describeCompactionStatus({ resultStatus: 'skipped', reasonCode: 'no_savings' }, tZh)).toMatchObject({ tone: 'skipped', label: '已跳过' });
    expect(describeCompactionStatus({ resultStatus: 'completed', resultStrategy: 'fallback_seal' }, tZh)).toMatchObject({ tone: 'fallback', label: '降级保底' });
    expect(describeCompactionStatus({ resultStatus: 'failed' }, tZh)).toMatchObject({ tone: 'failed', label: '失败' });

    expect(describeCompactionStrategy({ resultStrategy: 'l1_skeleton' }, tZh)).toMatchObject({ kind: 'lossless', label: '无损结构整理' });
    expect(describeCompactionStrategy({ resultStrategy: 'l2_summary' }, tZh)).toMatchObject({ kind: 'summary', label: '智能摘要交接' });
    expect(describeCompactionStrategy({ resultStrategy: 'fallback_seal' }, tZh)).toMatchObject({ kind: 'fallback', label: '保底归档' });
    expect(describeCompactionStrategy({ resultStrategy: 'head_truncate' }, tZh)).toMatchObject({ kind: 'recovery', label: '应急裁切恢复' });
    expect(describeCompactionStrategy({ resultStatus: 'skipped' }, tZh)).toMatchObject({ kind: 'none', label: '保持原样' });

    expect(describeCompactionPhase('pre_turn', tZh).label).toBe('回合前');
    expect(describeCompactionPhase('mid_turn', tZh).label).toBe('回合中');
    expect(describeCompactionPhase('background', tZh).label).toBe('后台整理');
    expect(describeCompactionRouteReason('cheapest_qualified', tZh)).toBe('自动选用性价比最优的合格模型');
    expect(describeCompactionMessageRole('tool', tZh)).toBe('工具输出');
    expect(describeCompactionMessageRole('system', tZh)).toBe('系统指令');
  });

  it('builds 1-2 sentence plain-language explanations naming kept anchors and archived items', () => {
    const completed = buildCompactionPlainExplanation({
      trigger: 'window',
      tokensBefore: 128_000,
      tokensAfter: 42_000,
      receipt: {
        status: 'completed',
        reasonCode: 'window_threshold',
        retention: {
          objectiveAnchored: true,
          summarizedMessages: 26,
          preservedTurns: 4,
          foldedToolRounds: 7,
          recentFiles: ['src/app.ts', 'src/index.ts'],
        },
        ledgerEpisode: {
          pinnedDecisions: ['Keep single canonical mapper'],
          unresolvedThreads: ['Verify live alignment'],
        },
      },
    }, tZh);
    expect(completed.why).toContain('窗口上限');
    expect(completed.what).toContain('26 条历史消息');
    expect(completed.what).toContain('7 轮长工具输出');
    expect(completed.what).toContain('核心目标');
    expect(completed.what).toContain('最近 4 轮完整对话');
    expect(completed.what).toContain('2 个关联文件路径');

    const skipped = buildCompactionPlainExplanation({
      resultStatus: 'skipped',
      reasonCode: 'cache_negative',
    }, tZh);
    expect(skipped.why).toContain('提示词缓存');
    expect(skipped.what).toContain('未改写');
  });

  it('computes proportional stacked token composition across all 6 snapshot categories', () => {
    const messages = [
      { role: 'system', content: 'You are a helpful coding assistant.' },
      { role: 'system', content: '<tool_definitions>read_file, edit_file</tool_definitions>' },
      {
        role: 'user',
        _isMeta: true,
        _compactionHandoff: { version: 'tofu.compaction-handoff/v1', phase: 'pre_turn' },
        content: '<compaction_handoff>\n## Objective\nPolish compaction UI\n</compaction_handoff>',
      },
      { role: 'user', content: 'Earlier user message from round 1' },
      {
        role: 'assistant',
        content: 'Checking files now.',
        tool_calls: [{ id: 'tc1', function: { name: 'read_file', arguments: '{"path":"src/main.rs"}' } }],
      },
      { role: 'tool', tool_call_id: 'tc1', content: 'fn main() { println!("hello world"); }'.repeat(20) },
      { role: 'user', content: 'Current turn request: make snapshot clear and localized.' },
      { role: 'assistant', content: 'Working on the redesign now.' },
    ];
    const archive = {
      tokensBefore: 128_000,
      tokensAfter: 42_000,
      tokenCountKind: 'exact',
      receipt: {
        contextBudget: { routeWindowTokens: 128_000 },
        retention: { objectiveAnchored: true, recentFiles: ['src/main.rs'] },
        ledgerEpisode: { pinnedDecisions: ['Use closed taxonomy'] },
      },
    };

    const comp = computeSnapshotTokenComposition(messages, archive, tZh);
    expect(comp.windowTokens).toBe(128_000);
    expect(comp.totalTokens).toBeGreaterThan(40_000);
    expect(comp.windowUsagePct).toBeGreaterThan(30);
    expect(comp.headroomTokens).toBeGreaterThan(80_000);
    const keys = comp.segments.map((s) => s.key);
    expect(keys).toEqual(['system', 'tools', 'memoryContext', 'history', 'toolOutputs', 'currentTurn']);
    expect(comp.segments.every((s) => s.tokens > 0 && (s.pctOfWindow ?? 0) > 0)).toBe(true);

    const sections = extractSnapshotSections(messages, archive);
    expect(sections.continuitySummary).toBe('## Objective\nPolish compaction UI');
    expect(sections.preservedFacts.objectiveAnchored).toBe(true);
    expect(sections.preservedFacts.touchedFiles).toEqual(['src/main.rs']);
    expect(sections.preservedFacts.decisions).toEqual(['Use closed taxonomy']);
    expect(sections.items).toHaveLength(messages.length);
    expect(sections.items[2].filterGroup).toBe('summary');
    expect(sections.items[5].filterGroup).toBe('tools');
    expect(sections.items[6].filterGroup).toBe('conversation');
  });

  it('strips handoff XML wrappers, summarizes tool args cleanly, and computes token impact & timestamps', () => {
    expect(stripHandoffEnvelope('<compaction_handoff version="1">\nClean summary\n</compaction_handoff>'))
      .toBe('Clean summary');
    const args = summarizeToolArguments('{"path":"src/app.ts","limit":20,"nested":{"a":1,"b":2}}');
    expect(args.summaryPairs).toEqual([
      { key: 'path', value: 'src/app.ts' },
      { key: 'limit', value: '20' },
      { key: 'nested', value: '{2}' },
    ]);
    const impact = computeCompactionTokenImpact({ tokensBefore: 128_000, tokensAfter: 42_000, tokenCountKind: 'exact' });
    expect(impact).toEqual({
      before: 128_000,
      after: 42_000,
      saved: 86_000,
      reductionPct: 67,
      afterBarPct: 33,
      estimated: false,
    });
    const ts = formatCompactionTimestamp(1_700_000_000_000, tZh, 1_700_000_300_000);
    expect(ts.relative).toBe('5 分钟前');
    expect(ts.combined).toContain('5 分钟前');
  });

  it('renders inline compaction block with localized reason title, status/strategy chips, explanation, and snapshot action', () => {
    const host = document.createElement('div');
    const block: Extract<ConversationBlockViewModel, { kind: 'compaction' }> = {
      blockId: 'cmp-1',
      kind: 'compaction',
      identitySource: 'contract',
      summaryMarkdown: '## Summary\nPreserved active goals.',
      source: {} as never,
      value: {
        blockId: 'cmp-1',
        archiveId: 'arch-42',
        trigger: 'window',
        tokensBefore: 120_000,
        tokensAfter: 36_000,
        messagesBefore: 40,
        messagesAfter: 12,
        foldedToolRounds: 5,
      },
    };
    const ports = {
      localizedText: (key: string, _fallback: string, params?: Readonly<Record<string, string | number>>) => tZh(key, params),
      renderSafeMarkdownHtml: (md: string) => `<p>${md}</p>`,
    } as unknown as ClassicConversationRendererPorts;

    renderCompactionBlock(host, block, ports);
    expect(host.querySelector('.compact-card-title')?.textContent).toBe('回合前自动瘦身');
    expect(host.querySelector('.compact-card-status')?.textContent).toBe('已压缩');
    expect(host.querySelector('.compact-card-strategy')?.textContent).toBe('智能摘要交接');
    expect(host.querySelector('.compact-card-explain-why')?.textContent).toContain('窗口上限');
    expect(host.querySelector('.compact-card-explain-what')?.textContent).toContain('5 轮长工具输出');
    const viewBtn = host.querySelector<HTMLButtonElement>('.compact-card-view');
    expect(viewBtn?.textContent).toBe('查看上下文快照');
    expect(viewBtn?.dataset.operation).toBe('arch-42');
  });

  it('re-exports compaction-snapshot-core helpers from compaction-snapshot-summary with identical references and behavior', () => {
    expect(summaryAdaptFallbackTranslator).toBe(coreAdaptFallbackTranslator);
    expect(summaryComputeCompactionTokenImpact).toBe(coreComputeCompactionTokenImpact);
    expect(summaryDescribeCompactionReason).toBe(coreDescribeCompactionReason);
    expect(summaryDescribeCompactionStatus).toBe(coreDescribeCompactionStatus);
    expect(summaryFormatTokenCompact).toBe(coreFormatTokenCompact);
    expect(CANONICAL_COMPACTION_REASON_CODES).toEqual(Object.keys(REASON_CATALOG));

    const fallbackTr = (key: string, fallback: string) => (key === 'compaction.status.compacted' ? 'Done' : fallback);
    const sample = { trigger: 'window', resultStatus: 'completed', tokensBefore: 50_000, tokensAfter: 12_500 };
    expect(coreAdaptFallbackTranslator(fallbackTr)('compaction.status.compacted')).toBe('Done');
    expect(coreAdaptFallbackTranslator(fallbackTr)('compaction.status.missing')).toBe('compaction.status.missing');
    expect(coreDescribeCompactionReason(sample, tEn)).toEqual(summaryDescribeCompactionReason(sample, tEn));
    expect(coreDescribeCompactionStatus(sample, tEn)).toEqual(summaryDescribeCompactionStatus(sample, tEn));
    expect(coreComputeCompactionTokenImpact(sample)).toEqual(summaryComputeCompactionTokenImpact(sample));
    expect(coreFormatTokenCompact(50_000)).toBe('50.0K');
    expect(summaryFormatTokenCompact(50_000)).toBe('50.0K');
  });
});


describe('ledger-internal synthetic compaction markers', () => {
  it('classifies ledger synthetic ids and unmeasured zero counts', () => {
    for (const id of [
      'ledger-synthetic:conv:sync:attempt:1',
      'ledger-synthetic:conv:overflow:2:attempt',
      'ledger-sync:conv:attempt:1',
      'ledger-overflow:conv:2:attempt',
      'summary-failed:legacy:3',
      '  failed:3  ',
    ]) {
      expect(isSyntheticCompactionArchiveId(id)).toBe(true);
    }
    expect(isSyntheticCompactionArchiveId('arch-42')).toBe(false);
    expect(isUnmeasuredCompactionCountKind('synthetic_zero')).toBe(true);
    expect(isUnmeasuredCompactionCountKind('estimated')).toBe(false);
    const impact = computeCompactionTokenImpact({
      tokensBefore: 0, tokensAfter: 0, reductionPercent: 0, tokenCountKind: 'synthetic_zero',
    });
    expect(impact).toEqual({
      before: 0, after: 0, saved: 0, reductionPct: null, afterBarPct: 0, estimated: false,
    });
  });

  it.each([
    'ledger-synthetic:conv:sync:attempt:1',
    'ledger-synthetic:conv:overflow:2:attempt',
    'ledger-sync:conv:attempt:1',
    'ledger-overflow:conv:2:attempt',
  ])('renders the ledger marker %s without a snapshot action or unmeasured token flow', archiveId => {
    const host = document.createElement('div');
    const block: Extract<ConversationBlockViewModel, { kind: 'compaction' }> = {
      blockId: 'cmp-ledger',
      kind: 'compaction',
      identitySource: 'contract',
      summaryMarkdown: '## Summary\nLedger compaction marker.',
      source: {} as never,
      value: {
        blockId: 'cmp-ledger',
        archiveId,
        trigger: 'reactive',
        tokensBefore: 0,
        tokensAfter: 0,
        reductionPercent: 0,
      },
    };
    const translate = loadLocaleTranslator('en');
    const ports = {
      localizedText: (key: string, fallback: string, params?: Readonly<Record<string, string | number>>) => (
        translate(key, params) === key ? fallback : translate(key, params)
      ),
      renderSafeMarkdownHtml: (md: string) => `<p>${md}</p>`,
    } as unknown as ClassicConversationRendererPorts;
    renderCompactionBlock(host, block, ports);
    expect(host.querySelector('.compact-card-view')).toBeNull();
    expect(host.querySelector('[data-conversation-action="open-compaction"]')).toBeNull();
    expect(host.querySelector('.compaction-token-flow')).toBeNull();
    expect(host.textContent).not.toContain('0% less');
  });

  it('keeps the snapshot action for a persisted archive id', () => {
    const host = document.createElement('div');
    const block: Extract<ConversationBlockViewModel, { kind: 'compaction' }> = {
      blockId: 'cmp-real',
      kind: 'compaction',
      identitySource: 'contract',
      summaryMarkdown: '## Summary\nPersisted archive.',
      source: {} as never,
      value: {
        blockId: 'cmp-real',
        archiveId: 'arch-real',
        trigger: 'window',
        tokensBefore: 1000,
        tokensAfter: 400,
      },
    };
    const translate = loadLocaleTranslator('en');
    const ports = {
      localizedText: (key: string, fallback: string, params?: Readonly<Record<string, string | number>>) => (
        translate(key, params) === key ? fallback : translate(key, params)
      ),
      renderSafeMarkdownHtml: (md: string) => `<p>${md}</p>`,
    } as unknown as ClassicConversationRendererPorts;
    renderCompactionBlock(host, block, ports);
    expect(host.querySelector<HTMLButtonElement>('.compact-card-view')?.dataset.operation).toBe('arch-real');
  });
});
