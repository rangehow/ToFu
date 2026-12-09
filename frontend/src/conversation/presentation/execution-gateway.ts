/** Display-only classification of unified and historical execution gateways.
 * Entry: executionGatewayMode. Never executes source or mutates wire evidence.
 * Unknown/oversized serialized arguments stay visible instead of being guessed. */
type Row = Readonly<Record<string, unknown>>;
type GatewayMode = 'program' | 'batch' | 'unknown';

function record(value: unknown): Row | undefined {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Row : undefined;
}

/** JSON.parse accepts duplicate keys; the gateway's JSON batch parser does not.
 * Scan an already valid, bounded JSON string without evaluating its contents. */
function hasDuplicateJsonKey(text: string): boolean {
  const stack: Array<{ keys: Set<string>; expectingKey: boolean } | null> = [];
  for (let i = 0; i < text.length; i++) {
    const character = text[i];
    if (character === '"') {
      const start = i++;
      while (i < text.length && text[i] !== '"') {
        if (text[i] === '\\') i++;
        i++;
      }
      const frame = stack[stack.length - 1];
      if (frame?.expectingKey) {
        const key = JSON.parse(text.slice(start, i + 1)) as string;
        if (frame.keys.has(key)) return true;
        frame.keys.add(key);
        frame.expectingKey = false;
      }
    } else if (character === '{') stack.push({ keys: new Set(), expectingKey: true });
    else if (character === '[') stack.push(null);
    else if (character === '}' || character === ']') stack.pop();
    else if (character === ',') {
      const frame = stack[stack.length - 1];
      if (frame) frame.expectingKey = true;
    }
  }
  return false;
}

export function isExecutionGatewayName(name: unknown): boolean {
  return name === 'execute' || name === 'execute_program' || name === 'execute_tools';
}

export function isBatchGatewayName(name: unknown): boolean {
  return name === 'execute' || name === 'execute_tools';
}

function isEmptyToolArgs(value: unknown): boolean {
  if (value === null || value === undefined) return true;
  if (typeof value === 'string') {
    const trimmed = value.trim();
    return trimmed === '' || trimmed === '{}';
  }
  const rec = record(value);
  return rec !== undefined && Object.keys(rec).length === 0;
}

/** Prefer hydrated round arguments when segment input is nullish, blank, or an empty `{}` placeholder. */
export function effectiveGatewayToolArgs(
  segmentInput: unknown,
  roundArgs: unknown,
): unknown {
  if (!isEmptyToolArgs(segmentInput)) return segmentInput;
  if (!isEmptyToolArgs(roundArgs)) return roundArgs;
  return segmentInput ?? roundArgs;
}

/** The unified wire reserves JSON objects containing calls/execution for batches.
 * Malformed JSON starting with either reserved field is also a batch failure.
 * Other input text is JavaScript, even if it happens to be valid JSON. */
export function executionGatewayMode(value: unknown): GatewayMode {
  const row = record(value);
  if (row?.toolName === 'execute_program') return 'program';
  if (row?.toolName === 'execute_tools') return 'batch';
  if (row?.toolName !== 'execute') return 'unknown';
  let args: unknown = row.toolArgs;
  if (typeof args === 'string') {
    if (args.length > 65_536) {
      const prefix = args.slice(0, 256).trimStart();
      if (/^\{\s*"(?:calls|execution)"\s*:/.test(prefix)
          || /^\{\s*"input"\s*:\s*"(?:\s|\\[nrt])*\{\s*\\?"(?:calls|execution)\\?"\s*:/.test(prefix)) {
        return 'batch';
      }
      return 'unknown';
    }
    try { args = JSON.parse(args) as unknown; } catch { return 'unknown'; }
  }
  const request = record(args);
  if (!request) return 'unknown';
  if (!Object.hasOwn(request, 'input')) return 'batch';
  if (Object.keys(request).length !== 1 || typeof request.input !== 'string' || !request.input.trim()) return 'batch';
  const text = request.input.trimStart();
  if (!text.startsWith('{')) return 'program';
  if (/^\{\s*"(?:calls|execution)"\s*:/.test(text)) return 'batch';
  if (text.length > 65_536) return 'unknown';
  try {
    const decoded = record(JSON.parse(text) as unknown);
    if (decoded && hasDuplicateJsonKey(text)) return 'batch';
    return decoded && (Object.hasOwn(decoded, 'calls') || Object.hasOwn(decoded, 'execution'))
      ? 'batch' : 'program';
  } catch {
    // The gateway reserves malformed double-quoted object text for JSON
    // rejection; it never retries those bytes as JavaScript.
    return /^\{\s*"/.test(text) ? 'batch' : 'program';
  }
}

export function isBatchExecutionGateway(value: unknown): boolean {
  return executionGatewayMode(value) === 'batch';
}
