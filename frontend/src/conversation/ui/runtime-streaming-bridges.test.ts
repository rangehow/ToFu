/** Unit coverage for retained runtime section streaming/gateway bridges (B1, B2). */
import { describe, expect, it, vi } from 'vitest';
import { isBatchExecutionGateway } from '../presentation/execution-gateway';
import { isActiveToolStatus } from '../presentation/tool-execution-groups';
import { swarmRoundStatusIsActive } from '../presentation/swarm-agent-presentation';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: 'utf8'): string;
}>('node:fs');
const { resolve, join } = await vi.importActual<{
  resolve(...parts: string[]): string;
  join(...parts: string[]): string;
}>('node:path');
const { fileURLToPath } = await vi.importActual<{
  fileURLToPath(url: string): string;
}>('node:url');
const vm = await vi.importActual<{
  createContext(sandbox: Record<string, unknown>): Record<string, unknown>;
  runInContext(code: string, context: Record<string, unknown>): unknown;
}>('node:vm');

const repoRoot = resolve(fileURLToPath(import.meta.url), '../../../../..');

function extractSectionSlice(relPath: string, startMarker: string, endMarker: string): string {
  const source = readFileSync(join(repoRoot, relPath), 'utf8');
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  if (start < 0 || end < 0) {
    throw new Error(`Could not locate markers in ${relPath}: ${startMarker} .. ${endMarker}`);
  }
  return source.slice(start, end);
}

describe('retained runtime bridges (B1, B2)', () => {
  it('conversation_turn_store defaults unhydrated live tool_use status to searching and leaves settled undefined (B1)', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/main/conversation_turn_store.js',
      '  renderToolBlockHtml(block, turn) {',
      '  renderInjectionBlockHtml(',
    );
    const seen: Array<Record<string, unknown>> = [];
    const context = {
      humanGuidancePresentation: { decorate: (_cid: string, round: Record<string, unknown>) => round },
      _renderToolSlot: (round: Record<string, unknown>) => { seen.push(round); return 'ok'; },
    };
    vm.createContext(context);
    vm.runInContext(`globalThis.ports = {${snippet}}`, context);
    const ports = (context as unknown as { ports: { renderToolBlockHtml: (b: unknown, t: unknown) => string } }).ports;

    const liveTurn = (status: string) => ({
      turnId: 't1', status, attemptId: 'a1', taskId: 'task1',
      source: { conversationId: 'conv', projection: { toolRounds: [] }, settlement: {} },
    });
    const unhydrated = { toolCallId: 'c1', name: 'read_files', input: { path: 'a.ts' }, source: { llmRound: 0 } };

    ports.renderToolBlockHtml(unhydrated, liveTurn('running'));
    ports.renderToolBlockHtml(unhydrated, liveTurn('pending'));
    ports.renderToolBlockHtml(unhydrated, liveTurn('completed'));
    ports.renderToolBlockHtml({ ...unhydrated, result: { status: 'queued' } }, liveTurn('running'));

    expect(seen[0].status).toBe('searching');
    expect(seen[1].status).toBe('searching');
    expect(seen[2].status).toBeUndefined();
    expect(seen[3].status).toBe('queued');
  });

  it('tool_rounds _renderTimerWaitingRow accepts active non-queued statuses (B1)', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/ui/tool_rounds.js',
      'function _renderTimerWaitingRow(round, ctx) {',
      '// Interactive stdin:',
    );
    const context = {
      isActiveToolStatus,
      _timerRecoveryPresentation: () => ({ polls: [], triggered: false }),
      _claimTimerPollRecovery: () => false,
      _recoverTimerPolls: () => {},
      Icon: () => '<svg></svg>',
      escapeHtml: (s: string) => s,
      t: (k: string) => k,
    };
    vm.createContext(context);
    vm.runInContext(snippet, context);
    const renderTimerWaiting = (context as unknown as {
      _renderTimerWaitingRow: (r: Record<string, unknown>, c: { q: string }) => string;
    })._renderTimerWaitingRow;

    for (const status of ['searching', 'running', 'executing', 'pending']) {
      expect(renderTimerWaiting({ toolName: 'timer_create', status }, { q: 'Watch build' })).toContain('ptool-spinner');
    }
    for (const status of ['queued', 'done', 'error']) {
      expect(renderTimerWaiting({ toolName: 'timer_create', status }, { q: 'Watch build' })).toBe('');
    }
  });

  it('core.js getToolRoundsFromMsg filters legacy execute_tools and unified execute batches while keeping JS programs (B2)', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/core.js',
      'function getToolRoundsFromMsg(msg) {',
      '/* ── Inbox-inject render-time rehydration',
    );
    const context = {
      isBatchExecutionGateway,
      _rehydrateInjectRows: (_msg: unknown, rounds: unknown[]) => rounds,
    };
    vm.createContext(context);
    vm.runInContext(snippet, context);
    const getRounds = (context as unknown as {
      getToolRoundsFromMsg: (msg: { toolRounds: unknown[] }) => Array<{ toolCallId: string }>;
    }).getToolRoundsFromMsg;

    const oversizedBatch = JSON.stringify({ calls: [{ name: 'write_file', arguments: { content: 'a'.repeat(70_000) } }] });
    const filtered = getRounds({
      toolRounds: [
        { toolCallId: 'legacy-batch', toolName: 'execute_tools', toolArgs: { calls: [] } },
        { toolCallId: 'unified-batch', toolName: 'execute', toolArgs: { input: '{"calls":[]}' } },
        { toolCallId: 'oversized-batch', toolName: 'execute', toolArgs: oversizedBatch },
        { toolCallId: 'unified-js', toolName: 'execute', toolArgs: { input: 'return 1;' } },
        { toolCallId: 'ordinary', toolName: 'read_files', toolArgs: { path: 'a.ts' } },
      ],
    });
    expect(filtered.map(r => r.toolCallId)).toEqual(['unified-js', 'ordinary']);
  });

  it('tool_rounds renderToolRoundsHTML and _renderUnifiedToolLine suppress unified batch gateways (B2)', () => {
    const renderAllSnippet = extractSectionSlice(
      'frontend/src/runtime/sections/ui/tool_rounds.js',
      'function renderToolRoundsHTML(rounds, isStreaming, segments) {',
      'function _toolElapsedDocumentHidden()',
    );
    const unifiedLineHead = extractSectionSlice(
      'frontend/src/runtime/sections/ui/tool_rounds.js',
      'function _renderUnifiedToolLine(round, isSearching) {',
      '  const svg = toolRoundSvg(round);',
    );
    let captured: Array<{ toolCallId: string }> = [];
    const context = {
      isBatchExecutionGateway,
      _isSupersededOrphanRound: () => false,
      _renderUnifiedGroup: (rounds: Array<{ toolCallId: string }>) => {
        captured = rounds;
        return 'ok';
      },
    };
    vm.createContext(context);
    vm.runInContext(renderAllSnippet, context);
    vm.runInContext(`${unifiedLineHead}\n  return "rendered";\n}`, context);
    const fn = context as unknown as {
      renderToolRoundsHTML: (rounds: unknown[]) => string;
      _renderUnifiedToolLine: (round: unknown, isSearching: boolean) => string;
    };

    const batchUnified = { toolCallId: 'b1', toolName: 'execute', toolArgs: { calls: [{ name: 'read_files', arguments: {} }] } };
    const jsUnified = { toolCallId: 'js1', toolName: 'execute', toolArgs: { input: 'return 1;' } };
    const ordinary = { toolCallId: 'o1', toolName: 'read_files', toolArgs: { path: 'x.ts' } };

    expect(fn._renderUnifiedToolLine(batchUnified, false)).toBe('');
    expect(fn._renderUnifiedToolLine({ toolCallId: 'b0', toolName: 'execute_tools' }, false)).toBe('');
    expect(fn._renderUnifiedToolLine(jsUnified, false)).toBe('rendered');

    fn.renderToolRoundsHTML([
      { toolCallId: 'b0', toolName: 'execute_tools' },
      batchUnified,
      jsUnified,
      ordinary,
    ]);
    expect(captured.map(r => r.toolCallId)).toEqual(['js1', 'o1']);
  });

  it('tool_rounds projects a pre-entry refusal envelope and keeps the exact text copyable', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/ui/tool_rounds.js',
      'function _toolRejectionDescriptor(round) {',
      '/* Synthetic context-injection presentation lives in the typed owner. */',
    );
    const escapeHtml = (value: unknown) => String(value)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
    const context = { escapeHtml, t: (key: string, fallback?: string) => fallback ?? key };
    vm.createContext(context);
    vm.runInContext(snippet, context);
    const render = (context as unknown as {
      _renderRejectedToolLine: (round: Record<string, unknown>, svg: string) => string;
    })._renderRejectedToolLine;
    const visibleOnly = (html: string) => html.replace(/<template[\s\S]*?<\/template>/g, '');

    /* The static guards refuse with a JSON envelope whose message carries real
     * newlines; printing it verbatim collapsed the refusal into one line with
     * literal "\n" and left the text uncopyable. */
    const envelope = JSON.stringify({
      kind: 'git_guard',
      classification: 'tree_destroying',
      message: '[git-guard] REFUSED before execution: git checkout -- a.ts\n'
        + 'Trigger segment 2: git checkout -- a.ts\n'
        + 'Next: inspect git status, then restate the command with an explicit ack.',
      diagnostics: { source: 'git_guard', segments: [] },
      nextAction: 'inspect git status, then restate the command with an explicit ack.',
    });
    const html = render({
      toolName: 'run_command',
      toolArgs: { command: 'git checkout -- a.ts' },
      rejection: { kind: 'refused_before_entry', reason: envelope },
    }, '<svg></svg>');

    const visible = visibleOnly(html);
    expect(visible).toContain('ptool-refusal-chip');
    expect(visible).toContain('git_guard');
    expect(visible).toContain('tree_destroying');
    expect(visible).toContain('[git-guard] REFUSED before execution');
    expect(visible).toContain('Trigger segment 2');
    expect(visible).toContain('<br>');
    expect(visible).not.toContain('\\n');
    expect(visible).not.toContain('&quot;kind&quot;');
    expect(visible).toContain('class="ptool-refusal-copy"');
    /* The reason the guard wrote is not duplicated below the message. */
    expect(visible.match(/inspect git status, then restate/g) ?? []).toHaveLength(1);

    /* Copy hands over the untouched envelope, not the projection. */
    const copied = /<template class="ptool-refusal-source">([\s\S]*?)<\/template>/.exec(html)?.[1] ?? '';
    const decoded = copied
      .replace(/&lt;/g, '<')
      .replace(/&gt;/g, '>')
      .replace(/&quot;/g, '"')
      .replace(/&#39;/g, "'")
      .replace(/&amp;/g, '&');
    expect(decoded).toBe(envelope);
  });

  it('tool_rounds keeps a prose schema rejection readable and still names its kind', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/ui/tool_rounds.js',
      'function _toolRejectionDescriptor(round) {',
      '/* Synthetic context-injection presentation lives in the typed owner. */',
    );
    const context = {
      escapeHtml: (value: unknown) => String(value),
      t: (key: string, fallback?: string) => fallback ?? key,
    };
    vm.createContext(context);
    vm.runInContext(snippet, context);
    const render = (context as unknown as {
      _renderRejectedToolLine: (round: Record<string, unknown>, svg: string) => string;
    })._renderRejectedToolLine;

    const html = render({
      toolName: 'read_file',
      query: 'read_file',
      rejection: { kind: 'schema_validation', reason: 'missing required parameter(s): path' },
    }, '<svg></svg>');

    expect(html).toContain('ptool-error-reason');
    expect(html).toContain('missing required parameter');
    expect(html).toContain('schema_validation');
    expect(html).toContain('class="ptool-refusal-copy"');
  });

  it('streaming_swarm_panel settled snapshot clears all active round statuses, not only searching (B1)', () => {
    const snippet = extractSectionSlice(
      'frontend/src/runtime/sections/ui/streaming_swarm_panel.js',
      '  if (round._swarmSnapshot && round._swarmSnapshot.settled',
      '  /* Wall-clock age is an offline fallback',
    );
    for (const status of ['searching', 'running', 'executing', 'pending', 'queued']) {
      const round: Record<string, unknown> = {
        status,
        _swarmActive: false,
        _asyncRunning: false,
        _swarmSnapshot: { settled: true, agents: [] },
      };
      const context = { round, swarmRoundStatusIsActive, Date };
      vm.createContext(context);
      vm.runInContext(snippet, context);
      expect(round.status).toBe('done');
      expect(round._swarmActive).toBe(false);
      expect(typeof round._swarmEndTime).toBe('number');
    }
  });
});
