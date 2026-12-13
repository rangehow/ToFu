/** Provider source classification — mirrors Rust `tofu_model_routing::subscriptions`.
 *
 * Classifies every provider card in Settings → Providers into one of three
 * mutually exclusive roles:
 * - `subscription_primary`: OAuth (`oauth_*`) or subscription plan-key provider
 * - `subscription_api_credit`: linked companion API credit (`sub_credit_*`)
 * - `standalone`: regular BYO / local / third-party API provider
 */

export type ProviderSourceRole =
  | 'standalone'
  | 'subscription_primary'
  | 'subscription_api_credit';

export interface ProviderSourceInfo {
  readonly role: ProviderSourceRole;
  readonly subscriptionId: string | null;
  readonly isLocalCli?: boolean;
}

const CREDIT_PREFIX = 'sub_credit_';
const OAUTH_PREFIX = 'oauth_';
const LOCAL_CLI_PREFIX = 'local_cli:';

const PLAN_PROVIDER_IDS = new Set([
  'ark_coding_plan',
  'bailian_coding_plan',
  'bailian_token_plan',
  'baidu_token_plan',
  'glm_coding_plan',
  'tencent_coding_plan',
  'minimax_mplan',
  'opencode_go',
  'command_code',
  'opendesign',
  'kimi_code',
]);

export function canonicalSubscriptionId(raw: string): string {
  const value = String(raw || '').trim();
  let core = value;
  if (core.startsWith(CREDIT_PREFIX)) core = core.slice(CREDIT_PREFIX.length);
  else if (core.startsWith(OAUTH_PREFIX)) core = core.slice(OAUTH_PREFIX.length);
  else if (core.startsWith(LOCAL_CLI_PREFIX)) core = core.slice(LOCAL_CLI_PREFIX.length);
  if (core === 'kimi_code') return 'kimi';
  if (core === 'opencode') return 'opencode_go';
  return core;
}

export function classifyProviderSource(providerId: string): ProviderSourceInfo {
  const pid = String(providerId || '').trim();
  if (!pid) return {role: 'standalone', subscriptionId: null};
  if (pid.startsWith(LOCAL_CLI_PREFIX) && pid.length > LOCAL_CLI_PREFIX.length) {
    return {
      role: 'subscription_primary',
      subscriptionId: canonicalSubscriptionId(pid),
      isLocalCli: true,
    };
  }
  if (pid.startsWith(CREDIT_PREFIX) && pid.length > CREDIT_PREFIX.length) {
    return {
      role: 'subscription_api_credit',
      subscriptionId: canonicalSubscriptionId(pid),
    };
  }
  if ((pid.startsWith(OAUTH_PREFIX) && pid.length > OAUTH_PREFIX.length)
      || PLAN_PROVIDER_IDS.has(pid)) {
    return {
      role: 'subscription_primary',
      subscriptionId: canonicalSubscriptionId(pid),
    };
  }
  return {role: 'standalone', subscriptionId: null};
}
