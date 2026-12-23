import { describe, expect, it } from 'vitest';
import {
  formatBytes,
  formatCompactCount,
  formatDurationMs,
  safeDate,
  safeIsoString,
  safeLocaleDate,
  safeLocaleDateTime,
  safeLocaleTime,
} from './format';

describe('core/format safe date and numeric formatters', () => {
  it('safeDate accepts valid inputs and rejects invalid/non-finite inputs', () => {
    expect(safeDate(0)?.getTime()).toBe(0);
    expect(safeDate(1792000000000)?.getTime()).toBe(1792000000000);
    expect(safeDate('2026-01-02T03:04:05.000Z')?.toISOString()).toBe('2026-01-02T03:04:05.000Z');
    expect(safeDate(new Date(1234))?.getTime()).toBe(1234);

    expect(safeDate(Number.NaN)).toBeNull();
    expect(safeDate(Number.POSITIVE_INFINITY)).toBeNull();
    expect(safeDate(1e20)).toBeNull();
    expect(safeDate(new Date('not-a-date'))).toBeNull();
    expect(safeDate('not-a-date')).toBeNull();
    expect(safeDate('')).toBeNull();
    expect(safeDate(null)).toBeNull();
    expect(safeDate(undefined)).toBeNull();
    expect(safeDate({})).toBeNull();
  });

  it('safeIsoString and safeLocale* never throw or emit Invalid Date', () => {
    expect(safeIsoString('2026-01-02T03:04:05.000Z')).toBe('2026-01-02T03:04:05.000Z');
    expect(safeIsoString(Number.NaN)).toBe('');
    expect(safeIsoString(Number.NaN, '—')).toBe('—');
    expect(safeIsoString(1e20, 'fallback')).toBe('fallback');
    expect(safeIsoString('garbage', '')).toBe('');

    expect(safeLocaleDateTime(Number.NaN, '—')).toBe('—');
    expect(safeLocaleDateTime('bad', '')).toBe('');
    expect(safeLocaleDateTime(1792000000000, '', 'en-US')).not.toBe('');
    expect(safeLocaleDateTime(1792000000000, '', 'en-US')).not.toContain('Invalid');

    expect(safeLocaleDate(Number.NaN, '—')).toBe('—');
    expect(safeLocaleDate(1792000000000, '', 'en-US')).not.toContain('Invalid');

    expect(safeLocaleTime(Number.NaN, '—')).toBe('—');
    expect(safeLocaleTime(1792000000000, '', 'en-US')).not.toContain('Invalid');
  });

  it('formatBytes handles decimal, binary, precision, and invalid values safely', () => {
    expect(formatBytes(0)).toBe('0 B');
    expect(formatBytes(512)).toBe('512 B');
    expect(formatBytes(1536)).toBe('1.5 KB');
    expect(formatBytes(4 * 1024 * 1024)).toBe('4.0 MB');
    expect(formatBytes(2 * 1024 ** 3, 2)).toBe('2.00 GB');

    expect(formatBytes(1024 * 1024, { binary: true, trimTrailingZero: true })).toBe('1 MiB');
    expect(formatBytes(21.6 * 1024, { binary: true, trimTrailingZero: true })).toBe('21.6 KiB');
    expect(formatBytes(770 * 1024, { roundAbove: 10 })).toBe('770 KB');

    expect(formatBytes(-10)).toBe('0 B');
    expect(formatBytes(Number.NaN)).toBe('0 B');
    expect(formatBytes(Number.POSITIVE_INFINITY)).toBe('0 B');
    expect(formatBytes(undefined, { fallback: '—' })).toBe('—');
    expect(formatBytes('123' as unknown, { fallback: '' })).toBe('');
  });

  it('formatDurationMs and formatCompactCount are safe on edge values', () => {
    expect(formatDurationMs(-5)).toBe('0ms');
    expect(formatDurationMs(Number.NaN)).toBe('0ms');
    expect(formatDurationMs(250)).toBe('250ms');
    expect(formatDurationMs(2500)).toBe('2.5s');
    expect(formatDurationMs(65_000)).toBe('1m 5s');
    expect(formatDurationMs(120_000)).toBe('2m');
    expect(formatDurationMs(3_660_000)).toBe('1h 1m');
    expect(formatDurationMs(3_600_000)).toBe('1h');

    expect(formatCompactCount(null)).toBe('0');
    expect(formatCompactCount(Number.NaN)).toBe('0');
    expect(formatCompactCount(42)).toBe('42');
    expect(formatCompactCount(1500)).toBe('1.5K');
    expect(formatCompactCount(2_500_000)).toBe('2.5M');
    expect(formatCompactCount(-3_200_000_000)).toBe('-3.2B');
  });
});
