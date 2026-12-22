/**
 * Canonical runtime value guards and crash-free JSON/clone primitives.
 *
 * Keeps frontend modules safe when server payloads, browser storage entries,
 * or imported JSON files arrive as `null`, `undefined`, primitives, arrays,
 * or partially migrated shapes.
 */

export function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

export function asRecord(value: unknown): Record<string, unknown> | null {
  return isRecord(value) ? value : null;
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
export function safeJsonParseRecord(raw: string | null | undefined): Record<string, unknown> | null {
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
