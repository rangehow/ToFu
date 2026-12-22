import { describe, expect, it } from 'vitest';
import {
  asFiniteNumber,
  asRecord,
  asString,
  asTrimmedString,
  isRecord,
  safeDeepClone,
  safeJsonParse,
  safeJsonParseRecord,
} from './value-guards';
import { readBrowserStorageJson } from './browser-storage';
import { errorMessage } from '../api/errors';
import { domainForKey } from '../i18n';

describe('core value-guards and robustness primitives', () => {
  it('distinguishes plain objects from arrays, null, and primitives', () => {
    expect(isRecord({ a: 1 })).toBe(true);
    expect(isRecord(null)).toBe(false);
    expect(isRecord(undefined)).toBe(false);
    expect(isRecord([1, 2])).toBe(false);
    expect(isRecord('text')).toBe(false);
    expect(asRecord({ k: 'v' })).toEqual({ k: 'v' });
    expect(asRecord([])).toBeNull();
  });

  it('safely narrows strings, numbers, JSON, and deep clones', () => {
    expect(asString('hi', 'x')).toBe('hi');
    expect(asString(null, 'x')).toBe('x');
    expect(asTrimmedString('  ok  ', 'x')).toBe('ok');
    expect(asFiniteNumber(42, 0)).toBe(42);
    expect(asFiniteNumber(Number.NaN, 7)).toBe(7);
    expect(asFiniteNumber(Number.POSITIVE_INFINITY, 7)).toBe(7);

    expect(safeJsonParse('{"a":1}', {})).toEqual({ a: 1 });
    expect(safeJsonParse('{broken', { ok: false })).toEqual({ ok: false });
    expect(safeJsonParseRecord('[1,2,3]')).toBeNull();
    expect(safeJsonParseRecord('{"a":1}')).toEqual({ a: 1 });

    expect(safeDeepClone(undefined)).toBeUndefined();
    expect(safeDeepClone(null)).toBeNull();
    const original = { nested: [1, { b: 2 }] };
    const copy = safeDeepClone(original);
    expect(copy).toEqual(original);
    expect(copy).not.toBe(original);
    expect(copy.nested).not.toBe(original.nested);
  });

  it('readBrowserStorageJson validates stored values and rejects corrupt/wrong-shape entries', () => {
    const store = new Map<string, string>([
      ['ok', '{"x":true}'],
      ['arr', '[1,2]'],
      ['bad', '{corrupt'],
    ]);
    const host = {
      localStorage: {
        getItem: (k: string) => store.get(k) ?? null,
      } as unknown as Storage,
    };
    expect(readBrowserStorageJson('ok', {}, isRecord, 'local', host)).toEqual({ x: true });
    expect(readBrowserStorageJson('arr', {}, isRecord, 'local', host)).toEqual({});
    expect(readBrowserStorageJson('bad', {}, isRecord, 'local', host)).toEqual({});
    expect(readBrowserStorageJson('missing', { d: 1 }, isRecord, 'local', host)).toEqual({ d: 1 });
  });

  it('errorMessage and domainForKey tolerate null/undefined/malformed inputs without throwing', () => {
    expect(errorMessage(new Error('boom'))).toBe('boom');
    expect(errorMessage({ detail: 'bad gateway' })).toBe('bad gateway');
    expect(errorMessage(null, 'fallback')).toBe('fallback');
    expect(domainForKey(undefined as unknown as string)).toBeUndefined();
    expect(domainForKey('')).toBeUndefined();
  });
});
