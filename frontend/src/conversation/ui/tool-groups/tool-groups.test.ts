// @vitest-environment jsdom
/** Active-status routing, batch-gateway filtering and timer/browser active presentation. */
import { describe, expect, it } from 'vitest';
import type { Translator } from '../../../i18n';
import { createToolGroupPresentation } from './index';
import { createToolGroupContext } from './context';
import { renderToolSegmentTimeline } from '../segment-timeline/index';
import { renderTimerCard } from '../timer-card/index';
import { createToolBrowserExecutionPresentation } from '../../presentation/tool-browser-execution-presentation';
import { computeExecutionBatches, presentToolExecutionPanel } from '../../presentation/tool-execution-groups';
import type { ToolGroupPorts, ToolGroupRound } from './contracts';

function makePorts(overrides: Partial<ToolGroupPorts> = {}): ToolGroupPorts {
  return {
    text: (key, values) => `${key}${values ? ` ${JSON.stringify(values)}` : ''}`,
    icon: name => `<svg data-icon="${name}"></svg>`,
    markdown: content => `<p>${content}</p>`,
    cleanTranslation: content => content,
    renderLine: (round, searching) => `<div class="line" data-searching="${String(searching)}" data-status="${String(round.status ?? '')}">${round.query ?? round.toolName}</div>`,
    renderSwarm: () => null,
    renderProgram: () => '<div class="program">program</div>',
    debugEnabled: () => false,
    taskIdForRound: () => '',
    debugLog: () => {},
    ...overrides,
  };
}

describe('active tool statuses across tool-groups, timeline, browser, and timer UI (B1)', () => {
  it.each(['searching', 'running', 'executing', 'pending', 'RUNNING'])(
    'routes %s rounds to the running/spinner line path in renderToolSlot',
    status => {
      const seen: Array<{ status: unknown; searching: boolean }> = [];
      const ui = createToolGroupPresentation(makePorts({
        renderLine: (round, searching) => {
          seen.push({ status: round.status, searching });
          return `<span data-searching="${String(searching)}"></span>`;
        },
      }));
      const round: ToolGroupRound = { roundNum: 1, toolCallId: 'c1', toolName: 'read_files', status, query: 'Read a.ts' };
      const html = ui.renderSlot(round, [round]);
      expect(seen).toEqual([{ status, searching: true }]);
      expect(html).toContain('data-searching="true"');
    },
  );

  it.each(['queued', 'done', 'error', 'aborted'])(
    'does not pass searching=true for %s rounds in renderToolSlot',
    status => {
      const seen: boolean[] = [];
      const ui = createToolGroupPresentation(makePorts({
        renderLine: (_round, searching) => { seen.push(searching); return '<span></span>'; },
      }));
      const round: ToolGroupRound = { roundNum: 1, toolCallId: 'c1', toolName: 'read_files', status };
      ui.renderSlot(round, [round]);
      expect(seen).toEqual([false]);
    },
  );

  it.each(['searching', 'running', 'executing', 'pending', 'queued'])(
    'marks renderToolPanel active for %s rounds',
    status => {
      const ui = createToolGroupPresentation(makePorts());
      const rounds: ToolGroupRound[] = [
        { roundNum: 1, toolCallId: 'c1', toolName: 'read_files', llmRound: 0, status, query: 'Read' },
      ];
      const html = ui.renderPanel(rounds);
      expect(html).toContain('ptool-panel-active');
      expect(html).not.toContain('data-collapsible="true"');
    },
  );

  it.each(['searching', 'running', 'executing', 'pending', 'queued'])(
    'marks renderToolSegmentTimeline active for %s rounds',
    status => {
      const ui = createToolGroupPresentation(makePorts());
      let receivedActive: boolean | undefined;
      const html = renderToolSegmentTimeline(
        [{ type: 'tool_use', id: 'c1', llmRound: 0 }],
        [{ roundNum: 1, toolCallId: 'c1', toolName: 'read_files', llmRound: 0, status, query: 'Read' }],
        {
          isSuperseded: () => false,
          groupSegments: (items, hasLlm) => computeExecutionBatches(items, hasLlm),
          createSession: rounds => ui.createSession(rounds),
          renderBatch: (_segs, rounds, _all, renderGroups) => renderGroups(rounds),
          panel: (real, all, anyActive) => {
            receivedActive = anyActive;
            return presentToolExecutionPanel(real, all, anyActive, k => k, v => v, '');
          },
        },
      );
      expect(receivedActive).toBe(true);
      expect(html).toContain('ptool-panel-active');
    },
  );

  it.each(['searching', 'running', 'executing', 'pending'])(
    'renders browser_execute_js with status=%s as running with spinner, never settled OK',
    status => {
      const presenter = createToolBrowserExecutionPresentation({
        translate: (key => key) as Translator,
      });
      const html = presenter.renderBrowserExecutionHtml(
        { toolName: 'browser_execute_js', toolCallId: 'b1', roundNum: 1, status, toolArgs: { code: '1+1' } },
        {},
        { iconHtml: '', rootPillHtml: '', rightControlsHtml: '' },
      );
      expect(html).toContain('ptool-cmd-running');
      expect(html).toContain('ptool-spinner');
      expect(html).not.toContain('ptool-cmd-ok');
    },
  );

  it('renders browser_execute_js expression alias and observed tabTitle cleanly', () => {
    const presenter = createToolBrowserExecutionPresentation({
      translate: (key => key) as Translator,
    });
    const html = presenter.renderBrowserExecutionHtml(
      {
        toolName: 'browser_execute_js',
        toolCallId: 'b2',
        roundNum: 2,
        status: 'done',
        toolArgs: { expression: 'document.title', description: 'Read page title' },
        toolContent: '{"ok":true,"value":"Inbox"}',
      },
      { tabTitle: 'Inbox — Mail', badge: 'ok' },
      { iconHtml: '', rootPillHtml: '', rightControlsHtml: '' },
      { bodyExpanded: true, outputExpanded: false },
    );
    expect(html).toContain('Inbox — Mail');
    expect(html).toContain('Read page title');
    expect(html).toContain('document.title');
    expect(html).toContain('data-cmd-key="b2"');
    expect(html).toContain('ptool-cmd-ok');
  });

  it.each(['searching', 'running', 'executing', 'pending'])(
    'renders renderTimerCard with status=%s as active with spinner and expanded body',
    status => {
      const html = renderTimerCard(
        { roundNum: 1, status, _timerTimerId: 'timer-123', _timerConditionKind: 'llm', _timerCheckInstruction: 'wait' },
        { polls: [{ pollNum: 1, decision: 'wait', reason: 'waiting' }], triggered: false },
        '',
        {
          text: (_key, fallback) => fallback,
          icon: () => '',
          formatTime: () => '12:00',
          now: () => 0,
        },
      );
      expect(html).toContain('ptool-spinner');
      expect(html).toContain('aria-expanded="true"');
    },
  );
});

describe('unified batch execution gateway filtering in tool-group contexts (B2)', () => {
  it('excludes legacy execute_tools and unified JSON-batch execute from standalone title index and group context', () => {
    const batchLegacy = {
      roundNum: 1, toolCallId: 'gw-legacy', toolName: 'execute_tools', llmRound: 0, status: 'done',
      query: 'Read', toolArgs: { calls: [] },
    } as ToolGroupRound;
    const batchUnified = {
      roundNum: 2, toolCallId: 'gw-unified', toolName: 'execute', llmRound: 0, status: 'done',
      query: 'Read', toolArgs: { input: '{"calls":[{"name":"read_files","arguments":{"path":"a.ts"}}]}' },
    } as ToolGroupRound;
    const childA = {
      roundNum: 3, toolCallId: 'c1', toolName: 'read_files', llmRound: 0, status: 'done',
      query: 'Read', toolArgs: { path: 'a.ts' },
    } as ToolGroupRound;
    const childB = {
      roundNum: 4, toolCallId: 'c2', toolName: 'read_files', llmRound: 0, status: 'done',
      query: 'Read', toolArgs: { path: 'b.ts' },
    } as ToolGroupRound;
    const rounds = [batchLegacy, batchUnified, childA, childB];

    const ctx = createToolGroupContext(rounds);
    expect(ctx.groups).toHaveLength(1);
    expect(ctx.groups[0].rounds.map(r => r.toolCallId)).toEqual(['c1', 'c2']);
    expect(ctx.suffix(childA)).toContain('path=a.ts');
    expect(ctx.suffix(childB)).toContain('path=b.ts');

    const ui = createToolGroupPresentation(makePorts());
    expect(ui.renderSlot(batchLegacy, rounds)).toBe('');
    expect(ui.renderSlot(batchUnified, rounds)).toBe('');
    expect(ui.renderSlot(childA, rounds)).toContain('path=a.ts');
    expect(ui.renderSlot(childB, rounds)).toContain('path=b.ts');

    // A batch container sharing the same query as a single child must not cause
    // a spurious discriminator suffix on the lone visible child.
    const loneRounds: ToolGroupRound[] = [
      batchUnified,
      { ...childA, toolName: 'execute', toolArgs: { input: 'return 1;' } } as ToolGroupRound,
    ];
    expect(ui.renderSlot(loneRounds[1], loneRounds)).not.toContain('input=');
  });
});
