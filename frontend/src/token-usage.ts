/** Token presentation only; billing authority is packages/tofu-core-utils/src/cost_engine.rs's normalize_usage /
 * split_input_tokens. Prefer each settled cost field independently, then usage.
 * Unlike billing's additive zero identity, missing display counts stay unknown.
 * Omitted optional cache buckets contribute zero ONLY when splitting a known
 * input count; cache-only usage cannot establish the complete prompt size.
 */
type RecordValue = Record<string, unknown>;

function record(value: unknown): RecordValue {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as RecordValue : {};
}

function count(value: unknown): number | null {
  if (typeof value !== 'number' && typeof value !== 'string') return null;
  if (typeof value === 'string' && !value.trim()) return null;
  const number = Number(value);
  return Number.isSafeInteger(number) && number >= 0 ? number : null;
}

// Gateway canonical zero placeholders must not mask a populated vendor alias.
// This mirrors normalize_usage; an explicit zero survives if no alias is > 0.
function alias(...values: unknown[]): number | null {
  const counts = values.map(count);
  return counts.find(value => value !== null && value > 0)
    ?? counts.find(value => value !== null) ?? null;
}

export function normalizeTokenUsage(usage: unknown, cost?: unknown) {
  const u = record(usage);
  const c = record(cost);
  const read = alias(
    u.cache_read_tokens,
    u.cache_read_input_tokens,
    u.cached_tokens,
    u.effectiveCachedTokens,
    u.prompt_cache_hit_tokens,
    u.cached_content_token_count,
    u.cachedContentTokenCount,
    u.cacheReadTokens,
    record(u.prompt_tokens_details).cached_tokens,
    record(u.input_tokens_details).cached_tokens,
  );
  const write = alias(
    u.cache_write_tokens,
    u.cache_creation_input_tokens,
    u.cacheWriteTokens,
  );
  const prompt = alias(u.prompt_tokens, u.inputTokens, u.promptTokenCount);
  const native = count(u.input_tokens);
  const hasResponsesDetails = Boolean(
    u.input_tokens_details && typeof u.input_tokens_details === 'object'
    && !Array.isArray(u.input_tokens_details),
  );
  const cached = (read ?? 0) + (write ?? 0);
  // Strict > is essential: equality is a fully cached OpenAI prompt, NOT an
  // Anthropic residual. Native cache keys take precedence on hybrid gateways;
  // when both input spellings exist, input_tokens is the native residual.
  // OpenAI Responses raw usage carries `input_tokens` + `input_tokens_details`
  // under OpenAI inclusive convention (never Anthropic residual).
  const anthropic = u.cache_read_input_tokens != null
    || u.cache_creation_input_tokens != null
    || (prompt !== null
      ? cached > prompt
      : (native !== null && (!hasResponsesDetails || cached > native)));
  const input = anthropic ? (native ?? prompt) : (prompt ?? native);
  const total = input === null ? null : anthropic ? input + cached : input;
  const uncached = input === null ? null : anthropic ? input : Math.max(0, input - cached);
  return {
    totalInputTokens: count(c.totalInputTokens) ?? total,
    inputTokens: count(c.inputTokens) ?? uncached,
    outputTokens: count(c.outputTokens)
      ?? alias(u.completion_tokens, u.output_tokens, u.outputTokens, u.candidatesTokenCount),
    cacheReadTokens: count(c.cacheReadTokens) ?? read,
    cacheWriteTokens: count(c.cacheWriteTokens) ?? write,
    thinkingTokens: alias(
      u.reasoning_tokens,
      u.thinking_tokens,
      u.thinkingTokens,
      u.thoughtsTokenCount,
      record(u.completion_tokens_details).reasoning_tokens,
      record(u.output_tokens_details).reasoning_tokens,
    ),
  };
}
