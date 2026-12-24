// @vitest-environment jsdom
/**
 * Cross-layer contract regression tests covering:
 *  - Steer image preview fallback via `attachmentId` / `sourceUrl`
 *  - Settings Export -> Import round-trip sanitization & RFC 7807 `detail` surfacing
 */
import { describe, expect, it, vi } from 'vitest';
import { createToolInjectionPresentation } from './presentation/tool-injection-presentation';
import type { ConversationBlockViewModel, ConversationTurnViewModel } from './presentation/conversation-view-model';
import type { ConversationBlockRenderContext } from './ui/surface-contracts';
import { featureRegistry } from '../feature-registry';
import { importServerConfig } from '../features/settings/config-import';
import { t } from '../i18n';

const injectionPresentation = (resolveMediaUrl: (url: string) => string = (url) => url) =>
  createToolInjectionPresentation({
    translate: t,
    renderMarkdown: (s) => `<p>${s}</p>`,
    iconHtml: () => '',
    resolveConversationTitle: () => '',
    resolveMediaUrl,
  });

const steerRound = (images: readonly unknown[]) => ({
  _userSteerInject: true,
  steerCount: 1,
  steerPreviews: [{ text: 'Check this screenshot', images }],
});

describe('cross-layer steer image previews', () => {
  it('renders steer image thumbnail from attachmentId using the registered /source route', () => {
    const html = injectionPresentation().renderInjectionHtml(
      steerRound([{ kind: 'image', attachmentId: 'img_steer_01', sizeBytes: 12_288 }]),
    );
    expect(html).toContain('/api/v4/media/attachments/img_steer_01/source');
    expect(html).not.toContain('/content');
    expect(html).toContain('12KB');
    expect(html).toContain('<img src="/api/v4/media/attachments/img_steer_01/source"');
  });

  it('applies the deployment media base path to the synthesized /source thumb URL', () => {
    const html = injectionPresentation((url) => `/base${url}`).renderInjectionHtml(
      steerRound([{ kind: 'image', attachmentId: 'img_steer_02' }]),
    );
    expect(html).toContain('src="/base/api/v4/media/attachments/img_steer_02/source"');
    expect(html).toContain('data-preview-src="/base/api/v4/media/attachments/img_steer_02/source"');
  });

  it('prefers the projection-supplied preview/sourceUrl/previewUrl over synthesizing from attachmentId', () => {
    const pres = injectionPresentation();
    expect(pres.renderInjectionHtml(steerRound([
      { kind: 'image', attachmentId: 'img_1', preview: '/api/images/uploaded.png' },
    ]))).toContain('src="/api/images/uploaded.png"');
    expect(pres.renderInjectionHtml(steerRound([
      { kind: 'image', attachmentId: 'img_2', sourceUrl: '/api/v4/media/attachments/img_2/source?inline=1' },
    ]))).toContain('src="/api/v4/media/attachments/img_2/source?inline=1"');
    expect(pres.renderInjectionHtml(steerRound([
      { kind: 'image', attachmentId: 'img_3', previewUrl: '/api/v4/media/attachments/img_3/preview' },
    ]))).toContain('src="/api/v4/media/attachments/img_3/preview"');
    // An unsafe explicit preview falls through to the attachmentId route, never an
    // unsafe <img src>; when no safe source exists the tile degrades honestly.
    const unsafe = pres.renderInjectionHtml(steerRound([
      { kind: 'image', attachmentId: 'img_4', preview: 'javascript:alert(1)' },
    ]));
    expect(unsafe).not.toContain('javascript:');
    expect(unsafe).toContain('src="/api/v4/media/attachments/img_4/source"');
  });

  it('shows an honest unavailable placeholder instead of a broken <img> for unresolvable/malformed images', () => {
    const html = injectionPresentation().renderInjectionHtml(steerRound([
      { kind: 'image' },
      { kind: 'image', preview: 'javascript:alert(1)' },
      { kind: 'image', attachmentId: '   ', preview: 'data:image/svg+xml,<svg/>' },
    ]));
    expect(html).not.toContain('<img');
    expect(html).not.toContain('javascript:');
    expect(html).not.toContain('data:image/svg');
    expect(html.match(/msg-img-thumb[^"]*placeholder/g)?.length).toBe(3);
    expect(html.match(/msg-img-placeholder-icon/g)?.length).toBe(3);
    // An entry that still carries an attachmentId falls back to the registered
    // original route (a real image), never to the unsafe explicit URL.
    const mixed = injectionPresentation().renderInjectionHtml(steerRound([
      { kind: 'image', preview: 'javascript:alert(1)' },
      { kind: 'image', attachmentId: 'img_ok', preview: 'data:image/svg+xml,<svg/>' },
    ]));
    expect(mixed.match(/<img /g)?.length).toBe(1);
    expect(mixed).toContain('src="/api/v4/media/attachments/img_ok/source"');
    expect(mixed).not.toContain('javascript:');
    expect(mixed).not.toContain('data:image/svg');
    expect(mixed.match(/msg-img-placeholder-icon/g)?.length).toBe(1);
  });

  it('renders an owner steer row visibly with its text, never inside a folded details chip', () => {
    const pres = createToolInjectionPresentation({
      translate: t,
      renderMarkdown: (s) => `<p>${s}</p>`,
      iconHtml: () => '',
      resolveConversationTitle: () => '',
      resolveMediaUrl: (url) => url,
    });
    const html = pres.renderInjectionHtml({
      _userSteerInject: true,
      steerCount: 1,
      steerPreviews: [{ text: '你们要配合把图修好' }],
    });
    expect(html).toContain('sw-steer-row');
    expect(html).toContain('你们要配合把图修好');
    expect(html).not.toContain('<details');
  });

  it('renders Rust-projected inbox injectionPayload directly without client XML regexes', () => {
    const pres = createToolInjectionPresentation({
      translate: t,
      renderMarkdown: (s) => `<p>${s}</p>`,
      iconHtml: () => '',
      resolveConversationTitle: () => '',
    });
    const html = pres.renderInjectionHtml({
      _inboxInject: true,
      inboxCount: 1,
      inboxAgentIds: ['worker-1'],
      inboxPreviews: [
        {
          agentId: 'worker-1',
          text: 'raw text ignored when structured injectionPayload is present',
          injectionPayload: {
            kind: 'swarm_update',
            agentId: 'worker-1',
            role: 'reviewer',
            status: 'completed',
            elapsed: '4.2',
            tokens: '1200',
            preview: 'All checks passed.',
            running: 0,
            pending: 0,
          },
        },
      ],
    });
    expect(html).toContain('worker-1');
    expect(html).toContain('reviewer');
    expect(html).toContain('All checks passed.');
    expect(html).not.toContain('sw-card-rawonly');
  });
});

describe('cross-layer settings export -> import round-trip & RFC 7807 errors', () => {
  it('strips read-only GET /api/v4/server-config keys before POST and surfaces RFC 7807 detail', async () => {
    const bridge = featureRegistry as unknown as Record<string, unknown>;
    const prevApi = bridge.Api;
    const prevDebug = bridge.debugLog;
    const prevRefresh = bridge._refreshServerConfigAfterSave;
    const prevOpen = bridge.openSettings;
    const prevShowToast = bridge.showToast;

    let sentPayload: Record<string, unknown> | null = null;
    const toasts: string[] = [];
    bridge.debugLog = () => {};
    bridge._refreshServerConfigAfterSave = async () => {};
    bridge.openSettings = () => {};
    bridge.showToast = (msg: string) => toasts.push(msg);

    const exportedGetResponse = {
      ok: true,
      server_info: { Python: '3.12' },
      network: { proxy_pool: [] },
      feature_flags: { debug_mode: false },
      context: { default_limit: 200000, per_model: {} },
      upload: { max_bytes: 1000000 },
      model_price_display: { base_currency: 'USD', usd_rates: { USD: 1, CNY: 7.2 } },
      presets: { default: 'claude-opus-4-6' },
      search: { skip_domains: ['example.com'] },
    };

    try {
      bridge.Api = {
        serverConfig: {
          update: vi.fn(async (payload: Record<string, unknown>) => {
            sentPayload = payload;
            return { json: async () => ({ ok: true }) };
          }),
        },
      };

      const file = new File([JSON.stringify(exportedGetResponse)], 'tofu-config.json', {
        type: 'application/json',
      });
      const input = document.createElement('input');
      Object.defineProperty(input, 'files', { value: [file] });
      await importServerConfig({ target: input } as unknown as Event);

      expect(sentPayload).toEqual({
        presets: { default: 'claude-opus-4-6' },
        search: { skip_domains: ['example.com'] },
      });

      // Now verify RFC 7807 Problem Details `detail` surfaces in failure feedback.
      const logged: string[] = [];
      bridge.debugLog = (msg: string) => logged.push(msg);
      bridge.Api = {
        serverConfig: {
          update: vi.fn(async () => ({
            json: async () => ({
              type: 'urn:tofu:problem:bad_request',
              title: 'Bad Request',
              status: 400,
              detail: 'Unexpected field(s): bogus_key',
            }),
          })),
        },
      };
      const badInput = document.createElement('input');
      Object.defineProperty(badInput, 'files', {
        value: [new File([JSON.stringify({ bogus_key: 1 })], 'bad.json', { type: 'application/json' })],
      });
      await importServerConfig({ target: badInput } as unknown as Event);
      expect(logged.some((line) => line.includes('Unexpected field(s): bogus_key'))).toBe(true);
    } finally {
      bridge.Api = prevApi;
      bridge.debugLog = prevDebug;
      bridge._refreshServerConfigAfterSave = prevRefresh;
      bridge.openSettings = prevOpen;
      bridge.showToast = prevShowToast;
    }
  });
});

const { readFileSync } = await vi.importActual<{
  readFileSync(path: string, encoding: 'utf8'): string;
}>('node:fs');
const { resolve } = await vi.importActual<{
  resolve(...paths: string[]): string;
}>('node:path');
const { cwd } = await vi.importActual<{
  cwd(): string;
}>('node:process');

function createDeferred<T>() {
  let resolvePromise!: (value: T | PromiseLike<T>) => void;
  const promise = new Promise<T>((res) => {
    resolvePromise = res;
  });
  return { promise, resolve: resolvePromise };
}

describe('lazy compaction and change-receipt block renderers', () => {
  const turn = { turnId: 'turn-1', status: 'completed', source: {} } as unknown as ConversationTurnViewModel;
  const context: ConversationBlockRenderContext = {
    conversationId: 'conv-1',
    lane: {} as ConversationBlockRenderContext['lane'],
    turn,
  };
  const ports = { renderSafeMarkdownHtml: (source: string) => `<p>${source}</p>` };
  const compactionBlock = {
    kind: 'compaction',
    blockId: 'cmp-1',
    identitySource: 'contract',
    source: {},
    value: { status: 'completed', tokensBefore: 1000, tokensAfter: 400 },
    summaryMarkdown: 'Condensed context',
  } as unknown as ConversationBlockViewModel;
  const fileChangesBlock = {
    kind: 'file-changes',
    blockId: 'fc-1',
    identitySource: 'contract',
    source: {},
    count: 1,
    files: [{ path: 'src/app.ts', action: 'edit' }],
    state: 'applied',
    commandAvailable: false,
  } as unknown as ConversationBlockViewModel;
  const provenanceBlock = {
    kind: 'provenance',
    blockId: 'prov-1',
    identitySource: 'contract',
    source: {},
    value: { source: 'context' },
  } as unknown as ConversationBlockViewModel;
  const rolledBackBlock = {
    kind: 'rolled-back',
    blockId: 'rb-1',
    identitySource: 'contract',
    source: {},
    value: { content: 'Interrupted answer' },
  } as unknown as ConversationBlockViewModel;

  const mountNode = () => {
    const node = document.createElement('div');
    document.body.append(node);
    return node;
  };

  it('dynamically loads compaction-block and change-receipt-blocks without static imports', () => {
    const source = readFileSync(
      resolve(cwd(), 'frontend/src/conversation/ui/classic-conversation-renderers-lazy.ts'),
      'utf8',
    );
    expect(source).not.toMatch(/(?:from|^\s*import)\s+['"]\.\/renderers\/compaction-block['"]/m);
    expect(source).not.toMatch(/(?:from|^\s*import)\s+['"]\.\/renderers\/change-receipt-blocks['"]/m);
    expect(source).toMatch(/createLazyLoader<[^>]*>\(\(\)\s*=>\s*import\(['"]\.\/renderers\/compaction-block['"]\)\)/);
    expect(source).toMatch(/createLazyLoader<[^>]*>\(\(\)\s*=>\s*import\(['"]\.\/renderers\/change-receipt-blocks['"]\)\)/);
  });

  it('renders compaction, file-changes, provenance, and rolled-back blocks asynchronously', async () => {
    vi.resetModules();
    const compactionNode = mountNode();
    const fileChangesNode = mountNode();
    const provenanceNode = mountNode();
    const rolledBackNode = mountNode();
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers(ports);
      renderers.renderBlock!(compactionNode, compactionBlock, context);
      renderers.renderBlock!(fileChangesNode, fileChangesBlock, context);
      renderers.renderBlock!(provenanceNode, provenanceBlock, context);
      renderers.renderBlock!(rolledBackNode, rolledBackBlock, context);

      expect(compactionNode.childElementCount).toBe(0);
      expect(fileChangesNode.childElementCount).toBe(0);
      expect(provenanceNode.childElementCount).toBe(0);
      expect(rolledBackNode.childElementCount).toBe(0);

      await vi.dynamicImportSettled();
      await vi.waitFor(() => {
        expect(compactionNode.querySelector('.compact-card .compaction-token-flow')).not.toBeNull();
        expect(fileChangesNode.querySelector('.fc-summary-text')?.textContent).toContain('1 file changed');
        expect(provenanceNode.querySelector('.conversation-provenance-fallback')).not.toBeNull();
        expect(rolledBackNode.querySelector('.thinking-block.content-prior')).not.toBeNull();
      });
    } finally {
      document.body.replaceChildren();
    }
  });

  it('cancels stale compaction and change-receipt renders on disposeBlock or superseded renderBlock', async () => {
    vi.resetModules();
    const compactionGate = createDeferred<void>();
    const changeReceiptGate = createDeferred<void>();
    const renderCompactionBlock = vi.fn((node: HTMLElement) => { node.textContent = 'compaction'; });
    const renderFileChangesBlock = vi.fn((node: HTMLElement) => { node.textContent = 'file-changes'; });
    const renderProvenanceBlock = vi.fn((node: HTMLElement) => { node.textContent = 'provenance'; });
    const renderRolledBackBlock = vi.fn((node: HTMLElement) => { node.textContent = 'rolled-back'; });
    vi.doMock('./ui/renderers/compaction-block', async () => {
      await compactionGate.promise;
      return { renderCompactionBlock };
    });
    vi.doMock('./ui/renderers/change-receipt-blocks', async () => {
      await changeReceiptGate.promise;
      return { renderFileChangesBlock, renderProvenanceBlock, renderRolledBackBlock };
    });

    const disposedCompaction = mountNode();
    const disposedReceipt = mountNode();
    const supersededCompaction = mountNode();
    const supersededReceipt = mountNode();
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers(ports);

      // Keep nodes connected so cancellation proves nodeEpochs enforcement.
      renderers.renderBlock!(disposedCompaction, compactionBlock, context);
      renderers.disposeBlock!(disposedCompaction);

      renderers.renderBlock!(disposedReceipt, rolledBackBlock, context);
      renderers.disposeBlock!(disposedReceipt);

      renderers.renderBlock!(supersededCompaction, compactionBlock, context);
      renderers.renderBlock!(supersededCompaction, provenanceBlock, context);

      renderers.renderBlock!(supersededReceipt, fileChangesBlock, context);
      renderers.renderBlock!(supersededReceipt, rolledBackBlock, context);

      compactionGate.resolve();
      changeReceiptGate.resolve();
      await vi.dynamicImportSettled();
      await vi.waitFor(() => {
        expect(supersededCompaction.textContent).toBe('provenance');
        expect(supersededReceipt.textContent).toBe('rolled-back');
      });

      expect(renderCompactionBlock).not.toHaveBeenCalled();
      expect(renderFileChangesBlock).not.toHaveBeenCalled();
      expect(renderProvenanceBlock).toHaveBeenCalledTimes(1);
      expect(renderRolledBackBlock).toHaveBeenCalledTimes(1);
      expect(disposedCompaction.textContent).toBe('');
      expect(disposedReceipt.textContent).toBe('');
    } finally {
      compactionGate.resolve();
      changeReceiptGate.resolve();
      vi.doUnmock('./ui/renderers/compaction-block');
      vi.doUnmock('./ui/renderers/change-receipt-blocks');
      vi.resetModules();
      document.body.replaceChildren();
    }
  });

  const originBlock = {
    kind: 'origin',
    blockId: 'origin-1',
    identitySource: 'contract',
    source: {},
    value: { blockId: 'origin-1', initiator: 'peer', sourceConversationId: 'conv-peer' },
  } as unknown as ConversationBlockViewModel;
  const contextBlock = {
    kind: 'context',
    blockId: 'ctx-1',
    identitySource: 'contract',
    source: {},
    value: { blockId: 'ctx-1', snapshot: { model: 'opus' } },
  } as unknown as ConversationBlockViewModel;
  const liveStatusBlock = {
    kind: 'live-status',
    blockId: 'live-1',
    identitySource: 'contract',
    source: {},
    value: { kind: 'attempt', phase: 'working', label: 'Working', detail: '' },
  } as unknown as ConversationBlockViewModel;

  it('dynamically loads context-blocks and live-status-block without static imports or text-blocks re-exports', () => {
    const lazySource = readFileSync(
      resolve(cwd(), 'frontend/src/conversation/ui/classic-conversation-renderers-lazy.ts'),
      'utf8',
    );
    const textBlocksSource = readFileSync(
      resolve(cwd(), 'frontend/src/conversation/ui/renderers/text-blocks.ts'),
      'utf8',
    );
    expect(lazySource).not.toMatch(/(?:from|^\s*import)\s+['"]\.\/renderers\/context-blocks['"]/m);
    expect(lazySource).not.toMatch(/(?:from|^\s*import)\s+['"]\.\/renderers\/live-status-block['"]/m);
    expect(lazySource).toMatch(
      /createLazyLoader<[^>]*>\(\(\)\s*=>\s*import\(['"]\.\/renderers\/context-blocks['"]\)\)/,
    );
    expect(lazySource).toMatch(
      /createLazyLoader<[^>]*>\(\(\)\s*=>\s*import\(['"]\.\/renderers\/live-status-block['"]\)\)/,
    );
    expect(textBlocksSource).not.toMatch(/\bexport\s+(?:function|const|let|var)\s+(?:renderLiveStatusBlock|disposeLiveStatusAnimation)\b/);
    expect(textBlocksSource).not.toMatch(/\bexport\s*\{[^}]*\b(?:renderLiveStatusBlock|disposeLiveStatusAnimation)\b/);
  });

  it('renders origin and context blocks lazily via context-blocks and cancels stale loads', async () => {
    vi.resetModules();
    const renderOriginBlock = vi.fn((node: HTMLElement) => {
      node.textContent = 'origin';
      node.hidden = false;
    });
    const renderContextBlock = vi.fn((node: HTMLElement) => {
      node.textContent = 'context';
      node.hidden = false;
    });
    const renderContextRail = vi.fn((node: HTMLElement, block: unknown) => {
      node.className = 'conversation-turn-context-rail turn-ctx';
      node.replaceChildren();
      if (!block) {
        node.hidden = true;
        return;
      }
      const facts = node.ownerDocument.createElement('div');
      facts.textContent = 'facts';
      node.append(facts);
      node.hidden = false;
    });
    vi.doMock('./ui/renderers/context-blocks', () => ({
      renderOriginBlock, renderContextBlock, renderContextRail,
    }));
    const originNode = mountNode();
    const contextNode = mountNode();
    const cancelledNode = mountNode();
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers(ports);

      renderers.renderBlock!(originNode, originBlock, context);
      renderers.renderBlock!(contextNode, contextBlock, context);
      expect(renderOriginBlock).not.toHaveBeenCalled();
      expect(renderContextBlock).not.toHaveBeenCalled();
      expect(contextNode.className).toBe('conversation-block conversation-block--context');
      expect(contextNode.hidden).toBe(true);

      renderers.renderBlock!(cancelledNode, originBlock, context);
      renderers.disposeBlock!(cancelledNode);

      await vi.dynamicImportSettled();
      await vi.waitFor(() => {
        expect(renderOriginBlock).toHaveBeenCalledTimes(1);
        expect(renderOriginBlock.mock.calls[0][0]).toBe(originNode);
        expect(renderContextBlock).toHaveBeenCalledTimes(1);
        expect(renderContextBlock.mock.calls[0][0]).toBe(contextNode);
        expect(originNode.textContent).toBe('origin');
        expect(contextNode.textContent).toBe('context');
      });
      expect(cancelledNode.textContent).toBe('');
    } finally {
      vi.doUnmock('./ui/renderers/context-blocks');
      vi.resetModules();
      document.body.replaceChildren();
    }
  });

  it('lazily renders the turn context rail, cancels in-flight loads on null, and syncs rail visibility', async () => {
    vi.resetModules();
    const renderContextRail = vi.fn((node: HTMLElement, block: unknown) => {
      node.className = 'conversation-turn-context-rail turn-ctx';
      node.replaceChildren();
      if (!block) {
        node.hidden = true;
        return;
      }
      const facts = node.ownerDocument.createElement('div');
      facts.textContent = 'rail facts';
      node.append(facts);
      node.hidden = false;
    });
    vi.doMock('./ui/renderers/context-blocks', () => ({
      renderOriginBlock: vi.fn(), renderContextBlock: vi.fn(), renderContextRail,
    }));
    const makeRail = () => {
      const turnNode = document.createElement('article');
      turnNode.dataset.turnId = 'turn-1';
      const rail = document.createElement('aside');
      rail.dataset.conversationPart = 'turn-context-rail';
      const card = document.createElement('div');
      card.dataset.conversationPart = 'turn-context-card';
      const content = document.createElement('div');
      content.dataset.conversationPart = 'turn-context-content';
      card.append(content);
      rail.append(card);
      turnNode.append(rail);
      document.body.append(turnNode);
      return { turnNode, rail, content };
    };
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers(ports);

      const inFlight = makeRail();
      renderers.renderTurnContextRail!(inFlight.content, contextBlock as never, context as never);
      expect(inFlight.content.className).toBe('conversation-turn-context-rail turn-ctx');
      expect(inFlight.content.hidden).toBe(true);
      expect(renderContextRail).not.toHaveBeenCalled();
      renderers.renderTurnContextRail!(inFlight.content, null, context as never);
      await vi.dynamicImportSettled();
      expect(renderContextRail).not.toHaveBeenCalled();
      expect(inFlight.content.hidden).toBe(true);
      expect(inFlight.rail.hidden).toBe(true);
      expect(inFlight.turnNode.dataset.hasContextRail).toBeUndefined();

      const resolved = makeRail();
      renderers.renderTurnContextRail!(resolved.content, contextBlock as never, context as never);
      await vi.dynamicImportSettled();
      await vi.waitFor(() => {
        expect(renderContextRail).toHaveBeenCalledTimes(1);
        expect(resolved.rail.hidden).toBe(false);
        expect(resolved.turnNode.dataset.hasContextRail).toBe('true');
      });

      renderers.renderTurnContextRail!(resolved.content, null, context as never);
      expect(resolved.content.hidden).toBe(true);
      expect(resolved.rail.hidden).toBe(true);
      expect(resolved.turnNode.dataset.hasContextRail).toBeUndefined();
    } finally {
      vi.doUnmock('./ui/renderers/context-blocks');
      vi.resetModules();
      document.body.replaceChildren();
    }
  });

  it('lazily renders live-status, disposes it after load, and treats early disposal as a no-op', async () => {
    vi.resetModules();
    const renderLiveStatusBlock = vi.fn((node: HTMLElement) => {
      node.textContent = 'live-status';
    });
    const disposeLiveStatusAnimation = vi.fn();
    vi.doMock('./ui/renderers/live-status-block', () => ({
      renderLiveStatusBlock, disposeLiveStatusAnimation,
    }));
    const node = mountNode();
    const early = mountNode();
    const cancelled = mountNode();
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers(ports);

      expect(() => renderers.disposeBlock!(early)).not.toThrow();
      expect(disposeLiveStatusAnimation).not.toHaveBeenCalled();

      renderers.renderBlock!(node, liveStatusBlock, context);
      renderers.renderBlock!(cancelled, liveStatusBlock, context);
      renderers.disposeBlock!(cancelled);
      expect(node.childElementCount).toBe(0);
      expect(renderLiveStatusBlock).not.toHaveBeenCalled();

      await vi.dynamicImportSettled();
      await vi.waitFor(() => {
        expect(renderLiveStatusBlock).toHaveBeenCalledTimes(1);
        expect(renderLiveStatusBlock.mock.calls[0][0]).toBe(node);
        expect(node.textContent).toBe('live-status');
      });
      expect(cancelled.textContent).toBe('');
      renderers.disposeBlock!(node);
      expect(disposeLiveStatusAnimation).toHaveBeenCalledTimes(1);
      expect(disposeLiveStatusAnimation).toHaveBeenCalledWith(node);
    } finally {
      vi.doUnmock('./ui/renderers/live-status-block');
      vi.resetModules();
      document.body.replaceChildren();
    }
  });

  const systemNoteBlock = {
    kind: 'system-note',
    blockId: 'sn-1',
    identitySource: 'contract',
    source: {},
    noteKind: 'context-injection',
    text: 'Injected memory text',
    provenance: { memoryPrefetch: { phase: 'done', selected: 1 } },
  } as unknown as ConversationBlockViewModel;

  const systemNoteGroupBlock = {
    kind: 'system-note-group',
    blockId: 'sng-1',
    identitySource: 'contract',
    source: {},
    items: [systemNoteBlock],
    provenance: { projectPathChange: { from: '/a', to: '/b' } },
  } as unknown as ConversationBlockViewModel;

  it('keeps eager shell entrypoints free of static imports of lazy-split compaction, provenance, and default-renderer modules', () => {
    const eagerFiles = [
      'frontend/src/conversation/ui/turn-context-rail/markup.ts',
      'frontend/src/features/conversation-bar/context-meter.ts',
      'frontend/src/runtime/sections/_prelude.js',
      'frontend/src/conversation/application/conversation-surface-controller-core.ts',
      'frontend/src/conversation/ui/surface-design-core.ts',
    ];
    const forbiddenModules = [
      'compaction-snapshot-summary',
      'turn-provenance',
      'surface-default-renderers',
      'program-execution-card',
    ];
    const staticImportOf = (moduleName: string) => new RegExp(
      `(?:^\\s*(?:import|export)\\s+(?!type\\s)[^;]*?\\bfrom|^\\s*import)\\s+['"][^'"]*/${moduleName}(?:\\.[jt]s)?['"]`,
      'm',
    );
    for (const file of eagerFiles) {
      const source = readFileSync(resolve(cwd(), file), 'utf8');
      for (const mod of forbiddenModules) {
        expect(source, `${file} must not statically import ${mod}`).not.toMatch(staticImportOf(mod));
      }
    }
  });

  it('resolves loadProvenancePorts asynchronously for provenance and system-note blocks and cancels stale renders', async () => {
    vi.resetModules();
    const provenanceGate = createDeferred<{
      renderProvenanceBlockHtml: () => string;
      renderContextProvenanceHtml: () => string;
      contextProvenanceFacts: () => readonly Record<string, unknown>[];
    }>();
    const loadProvenancePorts = vi.fn(() => provenanceGate.promise);
    const provenanceNode = mountNode();
    const systemNoteNode = mountNode();
    const systemNoteGroupNode = mountNode();
    const disposedNode = mountNode();
    const supersededNode = mountNode();
    try {
      const { createLazyClassicConversationRenderers } = await import('./ui/classic-conversation-renderers-lazy');
      const renderers = createLazyClassicConversationRenderers({
        ...ports,
        loadProvenancePorts: loadProvenancePorts as never,
      });

      renderers.renderBlock!(provenanceNode, provenanceBlock, context);
      renderers.renderBlock!(systemNoteNode, systemNoteBlock, context);
      renderers.renderBlock!(systemNoteGroupNode, systemNoteGroupBlock, context);

      // Keep nodes connected so cancellation proves nodeEpochs enforcement.
      renderers.renderBlock!(disposedNode, provenanceBlock, context);
      renderers.disposeBlock!(disposedNode);

      renderers.renderBlock!(supersededNode, systemNoteBlock, context);
      renderers.renderBlock!(supersededNode, rolledBackBlock, context);

      await vi.dynamicImportSettled();
      expect(provenanceNode.querySelector('.lazy-prov-rich')).toBeNull();
      expect(systemNoteNode.querySelector('.lazy-fact-body')).toBeNull();

      provenanceGate.resolve({
        renderProvenanceBlockHtml: () => '<div class="lazy-prov-rich">rich provenance</div>',
        renderContextProvenanceHtml: () => '<div class="lazy-ctx-receipt">ctx receipt</div>',
        contextProvenanceFacts: () => [{
          field: 'memoryPrefetch',
          state: 'done',
          glyph: 'brain',
          label: '1 memory',
          count: 1,
          headline: 'Prefetched 1 memory',
          detail: 'local',
          peek: 'memo',
          bodyHtml: '<p class="lazy-fact-body">memo body</p>',
        }],
      });

      await vi.waitFor(() => {
        expect(provenanceNode.querySelector('.lazy-prov-rich')?.textContent).toBe('rich provenance');
        expect(systemNoteNode.querySelector('.lazy-fact-body')?.textContent).toBe('memo body');
        expect(systemNoteGroupNode.querySelector('.lazy-ctx-receipt')?.textContent).toBe('ctx receipt');
        expect(supersededNode.querySelector('.thinking-block.content-prior')).not.toBeNull();
      });

      expect(loadProvenancePorts).toHaveBeenCalledTimes(1);
      expect(disposedNode.innerHTML).toBe('');
      expect(supersededNode.querySelector('.lazy-fact-body')).toBeNull();
    } finally {
      provenanceGate.resolve({
        renderProvenanceBlockHtml: () => '',
        renderContextProvenanceHtml: () => '',
        contextProvenanceFacts: () => [],
      });
      document.body.replaceChildren();
    }
  });

  it('splits awaiting login hints, passive provenance, and pending preferences inside createTurnProvenanceRendererPorts', async () => {
    const { createTurnProvenanceRendererPorts } = await import('./presentation/turn-provenance');
    const provPorts = createTurnProvenanceRendererPorts({ translate: t, iconHtml: () => '' });
    const html = provPorts.renderProvenanceBlockHtml({
      value: {
        mcpLoginHint: { phase: 'awaiting_approval', username: 'alice' },
        projectPathChange: { from: '/old', to: '/new' },
        preferencesLearned: [
          { id: 'p1', pending: true, summary: 'Prefer concise diffs' },
          { id: 'p2', pending: false, kind: 'added', summary: 'Use tabs' },
        ],
      },
    });
    expect(html).toContain('mp-login-hint');
    expect(html).toContain('data-context-provenance="true"');
    expect(html).toContain('pref-learned-box');
    expect(html).toContain('Prefer concise diffs');
    expect(html).toContain('Use tabs');
  });
});
