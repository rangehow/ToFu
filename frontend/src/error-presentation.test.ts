// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { ERROR_KIND_LABELS, createErrorEnvelopePresentation } from './error-presentation';
import type { Translator } from './i18n';
import en from './i18n/locales/en.json';
import zh from './i18n/locales/zh.json';
import ja from './i18n/locales/ja.json';
import ko from './i18n/locales/ko.json';
import fr from './i18n/locales/fr.json';
import de from './i18n/locales/de.json';
import ru from './i18n/locales/ru.json';

const translate = ((key: string) => key === 'err.k.internal.title'
  ? 'Internal error'
  : key === 'err.k.internal.hint' ? 'Check server logs.' : key) as Translator;
const presentation = createErrorEnvelopePresentation({ translate });

describe('error envelope text used by Toast callers', () => {
  it('keeps a public occurrence detail beside a generic localized title', () => {
    expect(presentation.errorEnvelopeMessage({
      kind: 'internal', message: 'Internal error',
      detail: 'ContractViolation: turn.status', source: 'conversation-sync',
    })).toBe('Internal error: ContractViolation: turn.status');
  });

  it('uses guidance when the backend has no occurrence detail', () => {
    expect(presentation.errorEnvelopeMessage({
      kind: 'internal', message: 'Internal error',
      hint: 'Reload the conversation.', source: 'conversation-sync',
    })).toBe('Internal error: Reload the conversation.');
  });

  it('gives a useful fallback without exposing JSON for a partial envelope', () => {
    expect(presentation.errorEnvelopeMessage({
      kind: 'internal', message: 'Internal error',
    })).toBe('Internal error: Check server logs.');
    expect(presentation.errorEnvelopeMessage({
      kind: 'internal', message: 'Internal error', detail: 'turn.status: required',
    })).toBe('Internal error: turn.status: required');
  });
});


describe('subscription sign-in recovery', () => {
  it.each(['oauth_reauth', 'internal'])('opens subscription settings for %s failures', kind => {
    const html = presentation.renderErrorEnvelope({kind, message: 'Internal error',
      detail: 'local request preparation failed: Codex subscription not logged in (no valid OAuth token)',
      titleKey: `err.k.${kind}.title`, hintKey: `err.k.${kind}.hint`});
    const host = document.createElement('div');
    host.innerHTML = html;
    const button = host.querySelector('button');
    expect(button?.textContent).toBe('err.subscription.signIn');
    expect(button?.getAttribute('data-tofu-action')).toBe("jumpToSetting('oauth')");
    expect(host.textContent).not.toContain('Check server logs.');
  });

  it('does not offer sign-in for unrelated internal errors', () => {
    const html = presentation.renderErrorEnvelope({kind: 'internal', message: 'Internal error',
      detail: 'TypeError: body conversion failed'});
    expect(html).not.toContain('error-block-signin-btn');
  });
});

describe('delivery_unknown error kind presentation', () => {
  it('labels delivery_unknown and never offers a replay or recovery action', () => {
    expect(ERROR_KIND_LABELS.delivery_unknown).toBe('Delivery outcome unknown');
    expect(presentation.errorEnvelopeKind({
      kind: 'delivery_unknown', message: 'Response lost after delivery',
    })).toBe('delivery_unknown');
    expect(presentation.errorEnvelopeKindLabel({
      kind: 'delivery_unknown', message: 'Response lost after delivery',
    })).toBe('Delivery outcome unknown');
    const html = presentation.renderErrorEnvelope({
      kind: 'delivery_unknown',
      severity: 'error',
      retryable: false,
      message: 'Response lost after delivery',
      detail: 'provider_delivery_unknown: response head failed: unexpected EOF',
    });
    expect(html).not.toContain('_recoverOfflineConversations');
    expect(html).not.toContain('data-tofu-action="retry"');
  });

  it('localizes the delivery_unknown chip, title and hint in both source locales', () => {
    for (const locale of [en, zh] as Readonly<Record<string, string>>[]) {
      expect(typeof locale['err.k.delivery_unknown.chip']).toBe('string');
      expect(typeof locale['err.k.delivery_unknown.title']).toBe('string');
      expect(typeof locale['err.k.delivery_unknown.hint']).toBe('string');
    }
  });
});

describe('external_runtime error kinds and diffReview.drawer localization', () => {
  const allLocales = [en, zh, ja, ko, fr, de, ru] as Readonly<Record<string, string>>[];

  it('labels external_runtime_unavailable and sibling external runtime kinds', () => {
    expect(ERROR_KIND_LABELS.external_runtime_unavailable).toBe('External runtime unavailable');
    expect(ERROR_KIND_LABELS.external_runtime_model_unavailable).toBe('Runtime model unavailable');
    expect(ERROR_KIND_LABELS.external_runtime_unsupported).toBe('Unsupported by runtime');
    expect(presentation.errorEnvelopeKindLabel({
      kind: 'external_runtime_unavailable',
      message: 'CLI failed',
    })).toBe('External runtime unavailable');
  });

  it('localizes diffReview.drawer and external_runtime error keys across all locales', () => {
    const requiredKeys = [
      'diffReview.drawer',
      'err.k.external_runtime_unavailable.chip',
      'err.k.external_runtime_unavailable.title',
      'err.k.external_runtime_unavailable.hint',
      'err.k.external_runtime_model_unavailable.chip',
      'err.k.external_runtime_model_unavailable.title',
      'err.k.external_runtime_model_unavailable.hint',
      'err.k.external_runtime_unsupported.chip',
      'err.k.external_runtime_unsupported.title',
      'err.k.external_runtime_unsupported.hint',
    ];
    for (const locale of allLocales) {
      for (const key of requiredKeys) {
        expect(typeof locale[key], `missing ${key}`).toBe('string');
        expect(locale[key].trim().length, `empty ${key}`).toBeGreaterThan(0);
      }
    }
  });
});
