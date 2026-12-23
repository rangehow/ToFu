// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { featureRegistry } from '../feature-registry';
import type { I18nKey } from '../i18n';
import {
  featureErrorMessage,
  featureGlobals,
  translateFeature,
  translateFeatureOr,
  translateFeatureStrict,
} from './feature-context';
import { encodeProjectIdSegment } from './paper/project-overview-client';

function decodeBase64UrlUtf8(encoded: string): string {
  const padded = encoded.replace(/-/g, '+').replace(/_/g, '/')
    + '='.repeat((4 - (encoded.length % 4)) % 4);
  const binary = atob(padded);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return new TextDecoder().decode(bytes);
}

describe('feature-context helpers', () => {
  it('translates via featureRegistry.t and respects fallback vs strict echoed-key semantics', () => {
    const prevT = featureRegistry.t;
    try {
      featureRegistry.t = undefined;
      expect(translateFeature('common.save' as I18nKey)).toBe('common.save');
      expect(translateFeatureOr('common.save' as I18nKey, 'Save')).toBe('Save');
      expect(translateFeatureStrict('common.save' as I18nKey, 'Save')).toBe('Save');

      featureRegistry.t = (key: string) => (key === 'common.save' ? '保存' : key);
      expect(translateFeature('common.save' as I18nKey)).toBe('保存');
      expect(translateFeatureOr('common.save' as I18nKey, 'Save')).toBe('保存');
      expect(translateFeatureOr('missing.key' as I18nKey, 'Fallback')).toBe('missing.key');
      expect(translateFeatureStrict('missing.key' as I18nKey, 'Fallback')).toBe('Fallback');

      featureRegistry.t = () => {
        throw new Error('i18n broken');
      };
      expect(translateFeature('common.save' as I18nKey)).toBe('common.save');
      expect(translateFeatureOr('common.save' as I18nKey, 'Safe')).toBe('Safe');
      expect(translateFeatureStrict('common.save' as I18nKey, 'Safe')).toBe('Safe');
    } finally {
      featureRegistry.t = prevT;
    }
  });

  it('prefers errorEnvelopeMessage when registered and falls back to api/errors errorMessage', () => {
    const prev = featureRegistry.errorEnvelopeMessage;
    try {
      featureRegistry.errorEnvelopeMessage = undefined;
      expect(featureErrorMessage(new Error('boom'), 'fallback')).toBe('boom');
      expect(featureErrorMessage({ detail: 'bad payload' }, 'fallback')).toBe('bad payload');
      expect(featureErrorMessage(null, 'fallback')).toBe('fallback');

      featureRegistry.errorEnvelopeMessage = () => 'Envelope detail';
      expect(featureErrorMessage(new Error('boom'), 'fallback')).toBe('Envelope detail');
      expect(featureGlobals<Record<string, unknown>>()).toBe(featureRegistry);
    } finally {
      featureRegistry.errorEnvelopeMessage = prev;
    }
  });

  it('encodes ASCII, CJK, and emoji project paths to URL-safe base64url without colliding', () => {
    expect(encodeProjectIdSegment('0123456789abcdef')).toBe('0123456789abcdef');
    const pathA = '/workspace/论文-α/实验';
    const pathB = '/workspace/论文-β/实验';
    const pathC = '/tmp/a+b/c?d/🚀';
    const encA = encodeProjectIdSegment(pathA);
    const encB = encodeProjectIdSegment(pathB);
    const encC = encodeProjectIdSegment(pathC);
    expect(encA).not.toBe('by-path');
    expect(encB).not.toBe('by-path');
    expect(encA).not.toBe(encB);
    expect(encA).toMatch(/^[A-Za-z0-9_-]+$/);
    expect(encC).toMatch(/^[A-Za-z0-9_-]+$/);
    expect(decodeBase64UrlUtf8(encA)).toBe(pathA);
    expect(decodeBase64UrlUtf8(encB)).toBe(pathB);
    expect(decodeBase64UrlUtf8(encC)).toBe(pathC);
  });
});
