/**
 * Shared runtime-registry context, translation fallback, and error-message
 * helpers for typed feature modules.
 *
 * Keeps feature modules off duplicated `featureRegistry` casts, `t(...)`
 * guards, and `errorEnvelopeMessage(...)` fallbacks without pulling feature
 * policy into `core/`.
 */
import { errorMessage } from '../api/errors';
import { featureRegistry } from '../feature-registry';
import type { I18nKey } from '../i18n';

interface FeatureContextGlobals {
  t?: (key: string, values?: Record<string, unknown>) => string;
  errorEnvelopeMessage?: (error: unknown) => string;
}

export function featureGlobals<T extends object = Record<string, unknown>>(): T {
  return featureRegistry as unknown as T;
}

/** Translate a key via the runtime i18n bridge, returning `key` if absent. */
export function translateFeature(
  key: I18nKey,
  values?: Record<string, unknown>,
): string {
  const translator = featureGlobals<FeatureContextGlobals>().t;
  if (typeof translator !== 'function') return key;
  try {
    const translated = values === undefined ? translator(key) : translator(key, values);
    return typeof translated === 'string' && translated ? translated : key;
  } catch {
    return key;
  }
}

/**
 * Translate a key via the runtime i18n bridge, falling back to `fallback`
 * when the translator is absent, throws, or returns an empty value.
 */
export function translateFeatureOr(
  key: I18nKey,
  fallback: string,
  values?: Record<string, unknown>,
): string {
  const translator = featureGlobals<FeatureContextGlobals>().t;
  if (typeof translator !== 'function') return fallback;
  try {
    const translated = values === undefined ? translator(key) : translator(key, values);
    if (typeof translated === 'string' && translated) {
      return translated;
    }
  } catch (error: unknown) {
    console.debug('[FeatureContext] translation unavailable:', key, error);
  }
  return fallback;
}

/**
 * Like `translateFeatureOr`, additionally treating an echoed raw `key`
 * (when the i18n bundle has no entry for `key`) as missing and returning `fallback`.
 */
export function translateFeatureStrict(
  key: I18nKey,
  fallback: string,
  values?: Record<string, unknown>,
): string {
  const translated = translateFeatureOr(key, '', values);
  return translated && translated !== key ? translated : fallback;
}

/**
 * Extract a concise user-facing error message, preferring the runtime's
 * structured `errorEnvelopeMessage` formatter when available and falling back
 * to the canonical `api/errors` extractor.
 */
export function featureErrorMessage(error: unknown, fallback = 'Request failed'): string {
  const helper = featureGlobals<FeatureContextGlobals>().errorEnvelopeMessage;
  if (typeof helper === 'function') {
    const formatted = helper(error);
    if (typeof formatted === 'string' && formatted.trim()) return formatted.trim();
  }
  return errorMessage(error, fallback);
}
