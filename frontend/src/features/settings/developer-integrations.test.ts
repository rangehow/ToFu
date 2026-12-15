// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import {
  buildChannelCallbackBox,
  buildMcpClientSnippet,
  buildMcpEndpointUrl,
  buildMcpPatScopes,
  populateIntegrationsTab,
  resetIntegrationsPanelForTests,
} from './developer-integrations';

describe('developer integrations Settings panel (MCP Server + Signed Webhooks + Channel Callback URLs)', () => {
  beforeEach(() => {
    resetIntegrationsPanelForTests();
    document.body.innerHTML = `<div id="developerIntegrationsRoot"></div>`;
  });

  it('builds scoped MCP URLs, PAT scopes, and Claude Code / Cursor / Codex configs', () => {
    const all = new Set<never>();
    expect(buildMcpEndpointUrl('https://demo.trycloudflare.com/', all)).toBe('https://demo.trycloudflare.com/mcp');
    expect(buildMcpPatScopes(all, true)).toEqual(['mcp:serve', 'chat']);

    const subset = new Set(['memory', 'search'] as const);
    expect(buildMcpEndpointUrl('https://demo.trycloudflare.com', subset))
      .toBe('https://demo.trycloudflare.com/mcp?profile=memory,search');
    expect(buildMcpPatScopes(subset, false)).toEqual(['mcp:serve', 'mcp:memory', 'mcp:search']);

    const claude = buildMcpClientSnippet('claude-code', 'https://demo.trycloudflare.com/mcp', 'tofu_live_abc');
    expect(claude).toContain('claude mcp add --transport http tofu');
    expect(claude).toContain('Bearer tofu_live_abc');

    const cursor = buildMcpClientSnippet('cursor', 'https://demo.trycloudflare.com/mcp', 'tofu_live_abc');
    expect(JSON.parse(cursor).mcpServers.tofu.url).toBe('https://demo.trycloudflare.com/mcp');

    const codex = buildMcpClientSnippet('codex', 'https://demo.trycloudflare.com/mcp', 'tofu_live_abc');
    expect(codex).toContain('[mcp_servers.tofu]');
    expect(codex).toContain('TOFU_API_TOKEN');
  });

  it('renders ToFu MCP Server wizard, generates scoped PAT, and manages Signed Webhooks + test receipts', async () => {
    const createKeyMock = vi.fn().mockResolvedValue({
      key: { id: 'key_1', name: 'IDE MCP Client', prefix: 'tofu_live_1234', scopes: ['mcp:serve', 'chat'] },
      token: 'tofu_live_1234567890abcdef',
    });
    const listKeysMock = vi.fn().mockResolvedValue({ keys: [] });
    const createWebhookMock = vi.fn().mockResolvedValue({
      subscription: {
        id: 'wh_1',
        url: 'https://hooks.example.com/tofu',
        channel: 'deliverable',
        task_id: '*',
        event_types: ['deliverable.completed', 'media_generation.settled'],
        created_at: 1700000000,
        disabled: false,
        secret: 'deadbeef0123456789',
      },
    });
    const testWebhookMock = vi.fn().mockResolvedValue({
      delivery: {
        id: 'whd_1',
        subscription_id: 'wh_1',
        url: 'https://hooks.example.com/tofu',
        channel: 'deliverable',
        task_id: '*',
        event_type: 'webhook.test',
        test: true,
        ok: true,
        status_code: 200,
        error: null,
        duration_ms: 42,
        delivered_at: 1700000001,
      },
    });

    const reg = featureRegistry as unknown as Record<string, unknown>;
    reg.Api = {
      keys: { list: listKeysMock, create: createKeyMock, revoke: vi.fn() },
      webhooks: {
        list: vi.fn().mockResolvedValue({ subs: [] }),
        create: createWebhookMock,
        update: vi.fn(),
        remove: vi.fn(),
        test: testWebhookMock,
        deliveries: vi.fn().mockResolvedValue({ subscription_id: 'wh_1', deliveries: [] }),
      },
    };

    await populateIntegrationsTab(document);
    expect(document.getElementById('tofuMcpServerWizardCard')).not.toBeNull();
    expect(document.getElementById('tofuSignedWebhooksCard')).not.toBeNull();

    // Generate PAT -> injects token directly into snippet & reveals one-time banner
    (document.getElementById('devIntGeneratePatBtn') as HTMLButtonElement).click();
    await vi.waitFor(() => {
      expect(createKeyMock).toHaveBeenCalledWith({
        name: 'IDE MCP Client',
        scopes: ['mcp:serve', 'chat'],
      });
      expect(document.getElementById('devIntRevealedPatBanner')?.textContent)
        .toContain('tofu_live_1234567890abcdef');
    });
    expect(document.getElementById('devIntMcpSnippet')?.textContent)
      .toContain('tofu_live_1234567890abcdef');

    // Create signed webhook -> shows secret banner -> send test event -> shows OK 200 receipt
    const urlInput = document.getElementById('devIntWebhookUrlInput') as HTMLInputElement;
    urlInput.value = 'https://hooks.example.com/tofu';
    urlInput.dispatchEvent(new Event('input'));
    (document.getElementById('devIntAddWebhookBtn') as HTMLButtonElement).click();

    await vi.waitFor(() => {
      expect(createWebhookMock).toHaveBeenCalled();
      expect(document.getElementById('devIntWebhookSecretBanner')?.textContent)
        .toContain('deadbeef0123456789');
    });

    const item = document.querySelector('[data-webhook-id="wh_1"]')!;
    const testBtn = [...item.querySelectorAll('button')].find((b) =>
      b.textContent?.includes('测试') || b.textContent?.toLowerCase().includes('test'));
    expect(testBtn).toBeDefined();
    testBtn!.click();

    await vi.waitFor(() => {
      expect(testWebhookMock).toHaveBeenCalledWith('wh_1');
      expect(document.querySelector('.dev-int-delivery-ok')?.textContent).toContain('OK 200');
    });
  });

  it('builds live Feishu and Webhook inbound callback URL boxes', () => {
    const feishu = buildChannelCallbackBox('feishu', 'settings.integrations.callbackUrlLabel');
    expect(feishu.el.textContent).toContain('/api/v4/channels/feishu/inbound');
    feishu.dispose();

    const webhook = buildChannelCallbackBox('webhook', 'settings.integrations.callbackUrlLabel');
    expect(webhook.el.textContent).toContain('/api/v4/channels/webhook/inbound');
    webhook.dispose();
  });
});
