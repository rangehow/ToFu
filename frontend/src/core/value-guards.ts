/**
 * Canonical runtime value guards and crash-free JSON/clone primitives.
 *
 * Keeps frontend modules safe when server payloads, browser storage entries,
 * or imported JSON files arrive as `null`, `undefined`, primitives, arrays,
 * or partially migrated shapes.
 */

export const EMPTY_RECORD: Readonly<Record<string, unknown>> = Object.freeze({});

export function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

export function asRecord(value: unknown): Record<string, unknown> | null {
  return isRecord(value) ? value : null;
}

export function asRecordOrEmpty(value: unknown): Readonly<Record<string, unknown>> {
  return isRecord(value) ? value : EMPTY_RECORD;
}

export function asString(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value : fallback;
}

export function asTrimmedString(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value.trim() : fallback;
}

export function asFiniteNumber(value: unknown, fallback: number): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
}

export function stringField(obj: unknown, key: string, fallback = ''): string {
  if (!isRecord(obj)) return fallback;
  const value = obj[key];
  return typeof value === 'string' ? value : fallback;
}

export function boundedText(
  value: unknown,
  limit: number,
  options?: { readonly ellipsis?: boolean; readonly tail?: boolean },
): string {
  const text = String(value ?? '');
  if (!Number.isFinite(limit) || limit <= 0) return '';
  const cap = Math.floor(limit);
  if (text.length <= cap) return text;
  if (options?.tail) {
    return options.ellipsis ? `…${text.slice(-cap)}` : text.slice(-cap);
  }
  return options?.ellipsis ? `${text.slice(0, cap)}…` : text.slice(0, cap);
}

export function nonNegativeInteger(value: unknown, fallback = 0): number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0
    ? value
    : fallback;
}

export function positiveInteger(value: unknown, fallback = 1): number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
    ? value
    : fallback;
}

export function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/** Parse JSON safely, returning `fallback` on invalid syntax or empty input. */
export function safeJsonParse<T = unknown>(raw: string | null | undefined, fallback: T): T {
  if (typeof raw !== 'string' || !raw.trim()) return fallback;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return fallback;
  }
}

/** Parse JSON expecting a plain object record, returning `null` otherwise. */
export function safeJsonParseRecord(raw: unknown): Record<string, unknown> | null {
  if (typeof raw !== 'string') return null;
  const parsed = safeJsonParse<unknown>(raw, null);
  return isRecord(parsed) ? parsed : null;
}

/**
 * Deep-clone a JSON-compatible value without crashing on `undefined`,
 * non-serializable values, or circular references.
 */
export function safeDeepClone<T>(value: T): T {
  if (value === null || value === undefined || typeof value !== 'object') {
    return value;
  }
  if (typeof structuredClone === 'function') {
    try {
      return structuredClone(value);
    } catch {
      // Fall back to JSON round-trip for proxy/DOM-adjacent plain objects.
    }
  }
  try {
    const encoded = JSON.stringify(value);
    if (encoded === undefined) return value;
    return JSON.parse(encoded) as T;
  } catch {
    return value;
  }
}
