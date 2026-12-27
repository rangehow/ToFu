// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  getSubscriptionGuide, renderSubscriptionGuide, subscriptionDisplayName,
} from './subscription-guides';
import { createSubscriptionAccountView } from './oauth-account-view';

const NativeNumberFormat = Intl.NumberFormat;
vi.spyOn(Intl, 'NumberFormat').mockImplementation(function (locales?: Intl.LocalesArgument, options?: Intl.NumberFormatOptions) {
  return new NativeNumberFormat(locales === undefined ? 'en-US' : locales, options);
});

const ALL_SUBSCRIPTIONS = [
  'codex', 'claude', 'antigravity', 'catpaw', 'kimi',
  'glm_coding_plan', 'bailian_token_plan', 'bailian_coding_plan',
  'ark_coding_plan', 'tencent_coding_plan', 'minimax_mplan',
  'baidu_token_plan', 'opencode_go', 'command_code', 'opendesign',
];

describe('subscription guides and account view ergonomics', () => {
  it('provides localized guides, steps, and price hints for every subscription', () => {
    for (const provider of ALL_SUBSCRIPTIONS) {
      const spec = getSubscriptionGuide(provider);
      expect(spec, `missing guide for ${provider}`).not.toBeNull();
      expect(spec!.stepsZh.length).toBeGreaterThanOrEqual(3);
      expect(spec!.stepsEn.length).toBeGreaterThanOrEqual(3);
      expect(subscriptionDisplayName(provider).length).toBeGreaterThan(0);
    }
  });

  it('auto-expands onboarding guide when unconnected and collapses when connected', () => {
    const host = document.createElement('div');
    renderSubscriptionGuide(host, { provider: 'glm_coding_plan', connected: false });
    const openDisclosure = host.querySelector<HTMLDetailsElement>('details.oauth-guide-disclosure');
    expect(openDisclosure?.open).toBe(true);
    expect(host.querySelectorAll('.oauth-guide-step').length).toBe(3);

    renderSubscriptionGuide(host, { provider: 'glm_coding_plan', connected: true });
    const closedDisclosure = host.querySelector<HTMLDetailsElement>('details.oauth-guide-disclosure');
    expect(closedDisclosure?.open).toBe(false);
  });

  it('omits noneSelected warning for a sole plan-key account and includes unattributed tokens in summary', () => {
    const root = document.createElement('div');
    let lastDetailsParams: Record<string, unknown> | undefined;
    const view = createSubscriptionAccountView(root, {
      multiAccount: true,
      isCurrent: () => true,
      refresh: () => {},
      confirmRemove: async () => true,
      text: (key, params) => {
        if (key === 'accountDetailsNoQuota') lastDetailsParams = params as Record<string, unknown>;
        return key === 'noneSelected' ? 'NONE_SELECTED_WARNING' : `${key}:${JSON.stringify(params ?? {})}`;
      },
    });
    expect(root.querySelector<HTMLElement>('details.oauth-account-details')?.hidden).toBe(true);
    view.present({
      provider: 'bailian_token_plan',
      selectedId: null,
      accounts: [{
        id: 'oa_1', alias: 'Main', status: 'ready', method: 'api_key',
        credentialId: 'cred_1', isDefault: false, keyHint: 'sk-sp-123456789012345678901234', expiresAt: 0,
      }],
      usage: {
        source: 'local_record',
        provider: 'bailian_token_plan',
        accounts: {},
        unknown: { requests: 12, tokens: 5_100_000, costUsd: 1.5, pricedRequests: 12, firstUsedAtMs: null, lastUsedAtMs: null },
      },
    });
    expect(root.textContent).not.toContain('NONE_SELECTED_WARNING');
    expect(lastDetailsParams?.tokenText).toBe('5.1M');
    expect(root.querySelector('.oauth-account-meta')?.textContent).toContain('…');
  });
});
