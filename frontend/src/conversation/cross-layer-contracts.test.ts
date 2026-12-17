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

describe('cross-layer steer image previews', () => {
  it('renders steer image thumbnail from attachmentId when preview is omitted by Rust turn.steer.commit', () => {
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
      steerPreviews: [
        {
          text: 'Check this screenshot',
          images: [{ kind: 'image', attachmentId: 'img_steer_01', sizeBytes: 12_288 }],
        },
      ],
    });
    expect(html).toContain('/api/v4/media/attachments/img_steer_01/content');
    expect(html).toContain('12KB');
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
});
