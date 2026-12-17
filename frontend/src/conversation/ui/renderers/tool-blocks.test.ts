// @vitest-environment jsdom
/** Program fallback retains the concurrent evidence-first presentation contract. */
import { expect, it, vi } from 'vitest';
import type { ConversationBlockViewModel, ConversationTurnViewModel } from '../../presentation/conversation-view-model';
import { createClassicConversationRenderers } from '../classic-conversation-renderers';
import { createLazyClassicConversationRenderers } from '../classic-conversation-renderers-lazy';
import { disposeToolBody, renderProgramBlock, renderToolBlock } from './tool-blocks';

const { JSDOM } = await vi.importActual<{
  JSDOM: new (markup: string) => { window: Pick<Window, 'document' | 'close'> };
}>('jsdom');

it.each(['completed', 'error'] as const)('keeps %s program evidence safe and distinguishes model handoff', status => {
  const dom = new JSDOM('<!doctype html><body></body>');
  try {
    const document = dom.window.document;
    const node = document.createElement('div');
    const block = {
      kind: 'program', blockId: 'program',
      round: { programStatus: status, programCode: 'tools.observe("choose");',

        programStats: { outcome: 'needs_model' },
        programResult: { kind: 'observation', reason: 'Choose evidence', data: '<script>unsafe()</script>' } },
    } as unknown as Extract<ConversationBlockViewModel, { kind: 'program' }>;
    const before = JSON.stringify(block);
    renderProgramBlock(node, block, {} as ConversationTurnViewModel, {
      renderSafeMarkdownHtml: () => { throw new Error('Program evidence must remain code'); },
    });
    const result = node.querySelector<HTMLDetailsElement>('.ptc-result')!;
    expect(result.querySelector('summary')?.textContent)
      .toBe(status === 'completed' ? 'Evidence for judgment' : 'Program result');
    expect(result.open).toBe(true);
    expect(node.querySelector<HTMLDetailsElement>('.ptc-code')?.open).toBe(false);
    expect(node.textContent).toContain(status === 'completed' ? 'Returned for model judgment' : 'Failed');
    expect(node.querySelector('script')).toBeNull();
    expect(node.textContent).toContain('<script>unsafe()</script>');
    expect(JSON.stringify(block)).toBe(before);
  } finally { dom.window.close(); }
});

it('repaints a mounted tool card when a late fact settles, and stops after disposal', () => {
  const dom = new JSDOM('<!doctype html><body></body>');
  try {
    const node = dom.window.document.createElement('div');
    const listeners = new Set<() => void>();
    let title = '';
    const block = {
      kind: 'tool', blockId: 'review', name: 'review_project_work', toolCallId: 'call_review',
      round: { toolName: 'review_project_work', status: 'done', toolContent: '{}' },
    } as unknown as Extract<ConversationBlockViewModel, { kind: 'tool' }>;
    const ports = {
      renderSafeMarkdownHtml: (source: string) => source,
      renderToolBlockHtml: () => `<details class="ptool-result-block" data-tool-card="review_project_work"><summary>${title}</summary></details>`,
      subscribeToolCards: (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    };
    renderToolBlock(node, block, { status: 'completed', source: {} } as unknown as ConversationTurnViewModel, ports);
    expect(node.querySelector('summary')?.textContent).toBe('');
    // Re-rendering replaces, never stacks, the subscription.
    renderToolBlock(node, block, { status: 'completed', source: {} } as unknown as ConversationTurnViewModel, ports);
    expect(listeners.size).toBe(1);
    title = 'Back up repositories';
    for (const listener of [...listeners]) listener();
    expect(node.querySelector('summary')?.textContent).toBe('Back up repositories');
    disposeToolBody(node);
    expect(listeners.size).toBe(0);
  } finally { dom.window.close(); }
});

it('prefers hydrated round.toolArgs over empty {} block.input for unified execute JS cards (B3)', () => {
  const node = document.createElement('div');
  const block = {
    kind: 'tool', blockId: 'exec-js', name: 'execute', toolCallId: 'exec-js',
    input: {},
    round: {
      toolName: 'execute', toolCallId: 'exec-js', status: 'running',
      toolArgs: { input: 'return await tools.read_files({path:"src/lib.rs"});' },
    },
  } as unknown as Extract<ConversationBlockViewModel, { kind: 'tool' }>;
  renderToolBlock(node, block, { status: 'running', source: {} } as unknown as ConversationTurnViewModel, {
    renderSafeMarkdownHtml: source => source,
  });
  expect(node.querySelector('.ptc-card')).not.toBeNull();
  expect(node.querySelector('.ptc-status')?.textContent).toBe('Waiting to start');
  expect(node.querySelector('.ptc-code code')?.textContent).toContain('tools.read_files');
});

it.each(['output', 'inspection'] as const)('aborts the pending %s when a lazy tool block retires', async read => {
  const node = document.createElement('div');
  document.body.append(node);
  const identity = { conversationId: 'conv', turnId: 'turn', ownerScope: 'main' };
  const request = vi.fn((_reference: unknown, signal: AbortSignal) => new Promise<never>((_, reject) => {
    signal.addEventListener('abort', () => reject(signal.reason), { once: true });
  }));
  const renderers = createLazyClassicConversationRenderers({
    renderSafeMarkdownHtml: text => text,
    renderToolBlockHtml: () => read === 'output'
      ? '<details data-lazy-tool-result><summary>Output</summary><div class="ptool-result-body"></div></details>'
      : '<div>Write</div>',
    loadToolResult: request,
    inspectToolEffect: request,
  });
  const name = read === 'output' ? 'read_files' : 'write_file';
  try {
    renderers.renderBlock!(node, {
      blockId: 'tool', identitySource: 'contract', source: {}, kind: 'tool', toolCallId: 'call',
      name, input: {}, result: {},
      round: read === 'output' ? {
        toolName: name, status: 'done', _snapshotToolResult: {
          ...identity, toolCallId: 'call', projectionRevision: 1, roundIndex: 0, preview: '', chars: 5000,
        },
      } : {
        toolName: name, status: 'error', executionEffect: {
          state: 'unknown', recovery: 'reconcile', scope: 'attempt', operationId: 'op',
          inspection: { ...identity, operationId: 'op' },
          reconciliation: {
            kind: 'project_file_write', taskId: 'task', changeId: 'change',
            basePath: '/project', path: 'file', rootIdentity: [1, 2], postDigest: 'digest', postBytes: 1,
          },
        },
      },
    }, { turn: { status: 'completed', source: identity } } as never);
    await vi.dynamicImportSettled();
    if (read === 'output') {
      const details = node.querySelector('details')!;
      details.open = true;
      details.dispatchEvent(new Event('toggle'));
    } else {
      node.querySelector<HTMLButtonElement>('[data-tool-effect-inspect]')!.click();
    }
    expect(request).toHaveBeenCalledTimes(1);
    renderers.disposeBlock!(node);
    expect(request.mock.calls[0][1].aborted).toBe(true);
  } finally {
    node.remove();
  }
});

it('binds lazy tool-result hydration on program blocks and retains loaded output across classic repaints (B5)', async () => {
  const node = document.createElement('div');
  document.body.appendChild(node);
  try {
    const fullPayload = JSON.stringify({ answer: 42, items: ['loaded-from-server'] });
    const reference = {
      conversationId: 'conv-1', turnId: 'turn-1', toolCallId: 'prog-1', roundIndex: 0,
      projectionRevision: 3, ownerScope: 'main', preview: '{"answer":42,', chars: fullPayload.length,
    };
    const block = {
      kind: 'program', blockId: 'program:prog-1', programCallId: 'prog-1', identitySource: 'contract',
      source: {},
      round: {
        _programSynthetic: true, _programCallId: 'prog-1',
        programStatus: 'completed', status: 'done',
        programCode: 'return { answer: 42 };',
        _snapshotToolResult: reference,
      },
    } as unknown as Extract<ConversationBlockViewModel, { kind: 'program' }>;
    const turn = { turnId: 'turn-1', status: 'completed', source: { conversationId: 'conv-1' } } as unknown as ConversationTurnViewModel;
    let loads = 0;
    const renderers = createClassicConversationRenderers({
      renderSafeMarkdownHtml: source => source,
      loadToolResult: async () => {
        loads += 1;
        return {
          ...reference, ok: true, contract: 'tofu.conversation-sync.tool-result/v1',
          toolContent: fullPayload,
        };
      },
    });
    renderers.renderBlock!(node, block, { conversationId: 'conv-1', lane: {} as never, turn });
    const resultDetails = node.querySelector<HTMLDetailsElement>('.ptc-result[data-lazy-tool-result]');
    expect(resultDetails).not.toBeNull();
    expect(resultDetails?.open).toBe(false);
    expect(loads).toBe(0);

    resultDetails!.open = true;
    resultDetails!.dispatchEvent(new Event('toggle'));
    await new Promise(resolve => setTimeout(resolve, 15));
    expect(loads).toBe(1);
    expect(node.querySelector('.ptc-result pre')?.textContent).toContain('loaded-from-server');

    // Re-rendering the same program block through classic renderers preserves the loaded result
    // without re-fetching or disposing lazy state.
    renderers.renderBlock!(node, block, { conversationId: 'conv-1', lane: {} as never, turn });
    expect(loads).toBe(1);
    expect(node.querySelector('.ptc-result pre')?.textContent).toContain('loaded-from-server');

    // Clearing _snapshotToolResult disposes lazy state cleanly.
    const settledBlock = {
      ...block,
      round: { ...block.round, _snapshotToolResult: undefined, programResult: { direct: true } },
    } as unknown as Extract<ConversationBlockViewModel, { kind: 'program' }>;
    renderProgramBlock(node, settledBlock, turn, { renderSafeMarkdownHtml: source => source });
    expect(node.querySelector('[data-lazy-tool-result]')).toBeNull();
    expect(node.querySelector('.ptc-result pre')?.textContent).toContain('"direct": true');
  } finally {
    node.remove();
  }
});
