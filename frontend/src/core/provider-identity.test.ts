import {describe, expect, it} from 'vitest';
import {providerIdentityLabel, resolveProviderIdentity} from './provider-identity';

const translate = (key: string) => `t:${key}`;

describe('shared provider identity', () => {
  it('recognizes the managed Codex subscription by id, host and legacy name', () => {
    for (const facts of [
      {providerId: 'oauth_codex'},
      {name: 'ChatGPT (Codex subscription)'},
      {displayName: 'Codex subscription'},
      {baseUrls: ['https://chatgpt.com/backend-api/codex']},
    ]) {
      const identity = resolveProviderIdentity(facts);
      expect(identity.key).toBe('codex_subscription');
      expect(identity.brand).toBe('openai');
      expect(identity.labelKey).toBe('settings.oauthProviderCodex');
    }
  });

  it('recognizes the Alibaba Bailian Token Plan by id and MaaS host', () => {
    for (const facts of [
      {providerId: 'bailian_token_plan', name: 'Token Plan'},
      {name: 'Token Plan',
       baseUrls: ['https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1']},
    ]) {
      const identity = resolveProviderIdentity(facts);
      expect(identity.key).toBe('bailian_token_plan');
      expect(identity.brand).toBe('bailian');
      expect(identity.labelKey).toBe('providerIdentity.bailianTokenPlan');
    }
  });

  it('keeps unrelated providers on their stored name and brand', () => {
    const qwen = resolveProviderIdentity({
      providerId: 'qwen-official', name: 'Qwen (DashScope)', brand: 'qwen',
      baseUrls: ['https://dashscope.aliyuncs.com/compatible-mode/v1'],
    });
    expect(qwen).toMatchObject({key: '', brand: 'qwen', labelKey: '',
      fallback: 'Qwen (DashScope)'});

    const opencode = resolveProviderIdentity({
      providerId: 'opencode_go', name: 'OpenCode Go', brand: 'opencode',
      baseUrls: ['https://opencode.ai/inference/go/openai/v1'],
    });
    expect(opencode).toMatchObject({key: '', brand: 'opencode', fallback: 'OpenCode Go'});

    const renamed = resolveProviderIdentity({
      providerId: 'byo', name: 'Gateway', displayName: 'My Gateway', brand: 'generic',
      baseUrls: ['https://gw.example/v1'],
    });
    expect(renamed).toMatchObject({key: '', brand: 'generic', fallback: 'My Gateway'});
  });

  it('localizes only recognized identities and keeps an owner name otherwise', () => {
    expect(providerIdentityLabel(resolveProviderIdentity({providerId: 'oauth_codex'}), translate))
      .toBe('t:settings.oauthProviderCodex');
    expect(providerIdentityLabel(resolveProviderIdentity({providerId: 'bailian_token_plan'}), translate))
      .toBe('t:providerIdentity.bailianTokenPlan');
    expect(providerIdentityLabel(
      resolveProviderIdentity({name: 'My Gateway', brand: 'generic'}), translate))
      .toBe('My Gateway');
  });
});