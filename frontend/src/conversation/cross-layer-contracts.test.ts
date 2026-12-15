// @vitest-environment jsdom
/**
 * Cross-layer contract regression tests covering:
 *  - Steer image preview fallback via `attachmentId` / `sourceUrl`
 *  - Settings Export -> Import round-trip sanitization & RFC 7807 `detail` surfacing
 */
import { describe, expect, it, vi } from 'vitest';
import { createToolInjectionPresentation } from './presentation/tool-injection-presentation';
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
