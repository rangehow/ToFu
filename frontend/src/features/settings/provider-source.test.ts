// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { canonicalSubscriptionId, classifyProviderSource } from './provider-source';

describe('provider source classification (mirrors Rust subscriptions authority)', () => {
  it('classifies OAuth and plan-key subscriptions as subscription_primary', () => {
    expect(classifyProviderSource('oauth_codex')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'codex',
    });
    expect(classifyProviderSource('oauth_claude')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'claude',
    });
    expect(classifyProviderSource('oauth_kimi')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'kimi',
    });
    expect(classifyProviderSource('kimi_code')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'kimi',
    });
    expect(classifyProviderSource('bailian_coding_plan')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'bailian_coding_plan',
    });
    expect(classifyProviderSource('opencode_go')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'opencode_go',
    });
    expect(classifyProviderSource('local_cli:opencode')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'opencode_go',
      isLocalCli: true,
    });
    expect(classifyProviderSource('local_cli:antigravity')).toEqual({
      role: 'subscription_primary',
      subscriptionId: 'antigravity',
      isLocalCli: true,
    });
  });

  it('classifies companion API credit providers as subscription_api_credit', () => {
    expect(classifyProviderSource('sub_credit_codex')).toEqual({
      role: 'subscription_api_credit',
      subscriptionId: 'codex',
    });
    expect(classifyProviderSource('sub_credit_kimi_code')).toEqual({
      role: 'subscription_api_credit',
      subscriptionId: 'kimi',
    });
    expect(classifyProviderSource('sub_credit_antigravity')).toEqual({
      role: 'subscription_api_credit',
      subscriptionId: 'antigravity',
    });
  });

  it('classifies regular BYO and local providers as standalone', () => {
    expect(classifyProviderSource('openrouter')).toEqual({
      role: 'standalone',
      subscriptionId: null,
    });
    expect(classifyProviderSource('local_ollama')).toEqual({
      role: 'standalone',
      subscriptionId: null,
    });
    expect(canonicalSubscriptionId('sub_credit_claude')).toBe('claude');
  });
});
