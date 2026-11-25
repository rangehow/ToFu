/**
 * Shared provider display identity.
 *
 * Responsibility: resolve one provider account's brand glyph key and the
 * canonical label key that every settings surface shows (服务商 list, chat
 * model picker, subscription sign-in). Entry points:
 * `resolveProviderIdentity`, `providerIdentityLabel`. Dependencies:
 * `model-brand-detection` for the pattern fallback; the translator is injected
 * so this core policy stays DOM- and catalog-free.
 *
 * A recognized identity (managed OAuth kind or a known endpoint host) wins
 * over the stored display name, so the same provider keeps one name and icon
 * in every surface and language even when an older authority row still carries
 * the previous English label. Unrecognized providers keep their owner-authored
 * name and stored brand unchanged.
 */
import type {I18nKey} from '../i18n';
import {detectModelBrand} from './model-brand-detection';

export interface ProviderIdentityFacts {
  providerId?: unknown;
  name?: unknown;
  displayName?: unknown;
  brand?: unknown;
  baseUrls?: readonly unknown[];
}

export interface ProviderIdentity {
  /** Stable identity key, '' when the provider has no recognized brand kind. */
  key: string;
  /** Brand glyph key for `brandIconHtml` / `_brandSvg`. */
  brand: string;
  /** i18n key of the canonical label, '' for owner-authored names. */
  labelKey: string;
  /** Stored display name used when no canonical label applies. */
  fallback: string;
}

// Pre-rename rows persist this display name; both spellings identify Codex.
const CODEX_NAMES = new Set(['chatgpt (codex subscription)', 'codex subscription']);
// Alibaba Bailian plan endpoints live under the Model Studio MaaS host.
// dashscope.aliyuncs.com stays the Qwen brand (see detectModelBrand).
const BAILIAN_HOST = /(^|\.)maas\.aliyuncs\.com$/i;

function text(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function hostOf(value: string): string {
  try {
    return new URL(value).hostname.toLowerCase();
  } catch {
    return '';
  }
}

function identityOf(key: string, brand: string, labelKey: I18nKey,
  fallback: string): ProviderIdentity {
  return {key, brand, labelKey, fallback};
}

export function resolveProviderIdentity(facts: ProviderIdentityFacts): ProviderIdentity {
  const providerId = text(facts.providerId);
  const name = text(facts.name);
  const displayName = text(facts.displayName) || name || providerId;
  const baseUrls = (facts.baseUrls || []).map(text).filter(Boolean);
  const hosts = baseUrls.map(hostOf);

  if (providerId === 'oauth_codex'
      || hosts.some(host => host === 'chatgpt.com')
      || CODEX_NAMES.has(name.toLowerCase())
      || CODEX_NAMES.has(displayName.toLowerCase())) {
    return identityOf('codex_subscription', 'openai',
      'settings.oauthProviderCodex', displayName);
  }
  if (providerId === 'bailian_token_plan' || hosts.some(host => BAILIAN_HOST.test(host))) {
    return identityOf('bailian_token_plan', 'bailian',
      'providerIdentity.bailianTokenPlan', displayName);
  }

  const storedBrand = text(facts.brand);
  const evidence = [name, providerId, ...baseUrls].join(' ');
  let brand = storedBrand === 'oauth'
    ? detectModelBrand(evidence)
    : (storedBrand || detectModelBrand(evidence));
  // Managed OAuth rows carry the generic 'oauth' marker; keep their existing
  // fallback so a family token still names the glyph.
  if (storedBrand === 'oauth' && brand === 'generic') {
    brand = /codex|chatgpt|openai/i.test(evidence) ? 'openai'
      : (/claude|anthropic/i.test(evidence) ? 'claude' : brand);
  }
  return {
    key: '',
    brand,
    labelKey: '',
    fallback: displayName,
  };
}

/** Localized label for one identity; unrecognized providers keep their name. */
export function providerIdentityLabel(
  identity: ProviderIdentity,
  translate: (key: I18nKey) => string,
): string {
  return identity.labelKey ? translate(identity.labelKey as I18nKey) : identity.fallback;
}