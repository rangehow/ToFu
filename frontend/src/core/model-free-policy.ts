/**
 * Frontend model-tier display policy.
 *
 * Only OpenCode's local CLI models carry an authoritative vendor free marker:
 * the `opencode_acp` runtime under the `opencode` subscription and the
 * `local_cli:opencode` routing provider. Every other local CLI runtime
 * (Antigravity/Neon, Qwen, Codex, Claude, Kiro, Copilot, Gemini, ...) keeps
 * subscription/quota semantics even when a stale or heuristic catalog row says
 * `free`. Non-CLI HTTP/OAuth offerings keep their existing tier classification.
 */

export const OPENCODE_CLI_PROVIDER_ID = 'local_cli:opencode';
export const OPENCODE_CLI_RUNTIME = 'opencode_acp';
export const OPENCODE_CLI_SUBSCRIPTION = 'opencode';
export const LOCAL_CLI_PROVIDER_PREFIX = 'local_cli:';

export function isLocalCliProviderId(providerId: unknown): boolean {
  return typeof providerId === 'string'
    && providerId.trim().startsWith(LOCAL_CLI_PROVIDER_PREFIX);
}

/** A provider row may display a free tier only when it is not a local CLI, or
 *  it is OpenCode's own local CLI provider. Callers still require explicit
 *  free evidence from the row/offering/deployment. */
export function providerMayCarryFreeTier(providerId: unknown, isLocalCli: boolean): boolean {
  if (!isLocalCli && !isLocalCliProviderId(providerId)) return true;
  return typeof providerId === 'string' && providerId.trim() === OPENCODE_CLI_PROVIDER_ID;
}

/** External runtime catalogs identify the CLI by runtime + subscription. Both
 *  must name OpenCode before an explicit per-model `free` marker counts. */
export function externalRuntimeMayCarryFreeTier(runtime: unknown, subscription: unknown): boolean {
  return typeof runtime === 'string' && runtime.trim() === OPENCODE_CLI_RUNTIME
    && typeof subscription === 'string' && subscription.trim() === OPENCODE_CLI_SUBSCRIPTION;
}
