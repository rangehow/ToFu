import { describe, expect, it } from 'vitest';
import {
  asFiniteNumber,
  asRecord,
  asRecordOrEmpty,
  asString,
  asTrimmedString,
  boundedText,
  escapeRegExp,
  isRecord,
  nonNegativeInteger,
  positiveInteger,
  safeDeepClone,
  safeJsonParse,
  safeJsonParseRecord,
  stringField,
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
    expect(asRecordOrEmpty({ k: 'v' })).toEqual({ k: 'v' });
    expect(asRecordOrEmpty(null)).toBe(asRecordOrEmpty([1, 2]));
    expect(Object.isFrozen(asRecordOrEmpty(null))).toBe(true);
  });

  it('narrows record fields, bounded text, safe integers, and regex escaping', () => {
    expect(stringField({ a: 'ok', n: 5 }, 'a')).toBe('ok');
    expect(stringField({ a: 'ok', n: 5 }, 'n', 'def')).toBe('def');
    expect(stringField(null, 'a', 'def')).toBe('def');
    expect(stringField(['a'], '0', 'def')).toBe('def');

    expect(boundedText('hello world', 5)).toBe('hello');
    expect(boundedText('hello world', 5, { ellipsis: true })).toBe('hello…');
    expect(boundedText('hello world', 5, { tail: true })).toBe('world');
    expect(boundedText('hello world', 5, { tail: true, ellipsis: true })).toBe('…world');
    expect(boundedText('hi', 10, { ellipsis: true })).toBe('hi');
    expect(boundedText(null, 5)).toBe('');
    expect(boundedText('abc', 0)).toBe('');

    expect(nonNegativeInteger(0)).toBe(0);
    expect(nonNegativeInteger(42)).toBe(42);
    expect(nonNegativeInteger(-1, 9)).toBe(9);
    expect(nonNegativeInteger(1.5, 9)).toBe(9);
    expect(nonNegativeInteger(Number.NaN, 9)).toBe(9);
    expect(nonNegativeInteger('5', 9)).toBe(9);

    expect(positiveInteger(1)).toBe(1);
    expect(positiveInteger(0, 7)).toBe(7);
    expect(positiveInteger(-3, 7)).toBe(7);
    expect(positiveInteger(2.5, 7)).toBe(7);

    expect(safeJsonParseRecord(123)).toBeNull();
    expect(safeJsonParseRecord({ a: 1 })).toBeNull();

    const raw = 'a+b*(c)?[d]{1}^$.|\\';
    expect(new RegExp(`^${escapeRegExp(raw)}$`).test(raw)).toBe(true);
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
