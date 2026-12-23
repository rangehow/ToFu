/**
 * Canonical, crash-free date, byte-size, duration, and compact-count formatters.
 *
 * Every helper tolerates `null`, `undefined`, `NaN`, `Infinity`, negative values,
 * and malformed date strings without throwing `RangeError` or emitting `"Invalid Date"`.
 */

export interface FormatBytesOptions {
  /** Decimal places for KB/KiB and larger units (default 1). */
  readonly decimals?: number;
  /** Use IEC binary suffixes (`B`, `KiB`, `MiB`, `GiB`, `TiB`) instead of `B`, `KB`, `MB`, `GB`, `TB`. */
  readonly binary?: boolean;
  /** Strip trailing `.0` decimals (e.g. `1.0 MiB` -> `1 MiB`). */
  readonly trimTrailingZero?: boolean;
  /** Fallback text when input is non-finite, non-numeric, or negative (default `'0 B'`). */
  readonly fallback?: string;
  /** Omit decimal places when the scaled value is at or above this threshold. */
  readonly roundAbove?: number;
}

const DECIMAL_BYTE_UNITS = ['B', 'KB', 'MB', 'GB', 'TB'] as const;
const BINARY_BYTE_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB'] as const;

/** Parse any timestamp/Date/ISO string into a valid `Date`, or `null` if invalid. */
export function safeDate(input: unknown): Date | null {
  if (input instanceof Date) {
    return Number.isFinite(input.getTime()) ? input : null;
  }
  if (typeof input === 'number') {
    if (!Number.isFinite(input)) return null;
    const date = new Date(input);
    return Number.isFinite(date.getTime()) ? date : null;
  }
  if (typeof input === 'string') {
    const trimmed = input.trim();
    if (!trimmed) return null;
    const date = new Date(trimmed);
    return Number.isFinite(date.getTime()) ? date : null;
  }
  return null;
}

/** Return an ISO-8601 timestamp string, or `fallback` when the input is invalid. */
export function safeIsoString(input: unknown, fallback = ''): string {
  const date = safeDate(input);
  return date ? date.toISOString() : fallback;
}

/** Format a date/time in the requested locale, or `fallback` when the input is invalid. */
export function safeLocaleDateTime(
  input: unknown,
  fallback = '',
  locales?: Intl.LocalesArgument,
  options?: Intl.DateTimeFormatOptions,
): string {
  const date = safeDate(input);
  if (!date) return fallback;
  try {
    return options ? date.toLocaleString(locales, options) : date.toLocaleString(locales);
  } catch {
    return date.toISOString();
  }
}

/** Format a calendar date in the requested locale, or `fallback` when the input is invalid. */
export function safeLocaleDate(
  input: unknown,
  fallback = '',
  locales?: Intl.LocalesArgument,
  options?: Intl.DateTimeFormatOptions,
): string {
  const date = safeDate(input);
  if (!date) return fallback;
  try {
    return options ? date.toLocaleDateString(locales, options) : date.toLocaleDateString(locales);
  } catch {
    return date.toISOString().slice(0, 10);
  }
}

/** Format a wall-clock time in the requested locale, or `fallback` when the input is invalid. */
export function safeLocaleTime(
  input: unknown,
  fallback = '',
  locales?: Intl.LocalesArgument,
  options?: Intl.DateTimeFormatOptions,
): string {
  const date = safeDate(input);
  if (!date) return fallback;
  try {
    return options ? date.toLocaleTimeString(locales, options) : date.toLocaleTimeString(locales);
  } catch {
    return date.toISOString().slice(11, 16);
  }
}

/**
 * Format a byte count into human-readable units (`B`, `KB`, `MB`, `GB`, `TB` by default,
 * or IEC `KiB`..`TiB` when `options.binary` is true). Safe on negative/NaN/Infinity inputs.
 */
export function formatBytes(
  bytes: unknown,
  decimalsOrOptions?: number | FormatBytesOptions,
): string {
  const opts: FormatBytesOptions = typeof decimalsOrOptions === 'number'
    ? { decimals: decimalsOrOptions }
    : (decimalsOrOptions ?? {});
  const fallback = opts.fallback ?? '0 B';
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes < 0) {
    return fallback;
  }
  const units = opts.binary ? BINARY_BYTE_UNITS : DECIMAL_BYTE_UNITS;
  if (bytes < 1024) {
    return `${Math.round(bytes)} ${units[0]}`;
  }
  const decimals = typeof opts.decimals === 'number' && Number.isFinite(opts.decimals) && opts.decimals >= 0
    ? Math.floor(opts.decimals)
    : 1;
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const roundAbove = opts.roundAbove;
  let formatted: string;
  if (typeof roundAbove === 'number' && value >= roundAbove) {
    formatted = String(Math.round(value));
  } else {
    formatted = value.toFixed(decimals);
    if (opts.trimTrailingZero && decimals > 0) {
      formatted = String(Number(formatted));
    }
  }
  return `${formatted} ${units[unit]}`;
}

/** Format a millisecond duration cleanly without producing `NaN` or negative strings. */
export function formatDurationMs(ms: unknown): string {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return '0ms';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const totalSec = Math.round(ms / 1000);
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  if (hours > 0) return mins > 0 ? `${hours}h ${mins}m` : `${hours}h`;
  return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

/** Format large counts compactly (`1.2K`, `3.4M`, `5.6B`) safely. */
export function formatCompactCount(n: unknown): string {
  if (n === null || n === undefined || n === '') return '0';
  const value = typeof n === 'number' ? n : Number(n);
  if (!Number.isFinite(value)) return '0';
  const sign = value < 0 ? '-' : '';
  const abs = Math.abs(value);
  if (abs >= 1_000_000_000) return `${sign}${(abs / 1_000_000_000).toFixed(1)}B`;
  if (abs >= 1_000_000) return `${sign}${(abs / 1_000_000).toFixed(1)}M`;
  if (abs >= 1_000) return `${sign}${(abs / 1_000).toFixed(1)}K`;
  return `${sign}${Math.round(abs)}`;
}
