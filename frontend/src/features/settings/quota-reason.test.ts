import {describe, expect, it} from 'vitest';
import {quotaReasonCopy} from './quota-reason';

describe('quotaReasonCopy', () => {
  it('names the credential a plan key cannot present', () => {
    expect(quotaReasonCopy('account_credential_required'))
      .toBe('quotaReasonAccountCredential');
  });

  it('names the vendor CLI as the only quota surface', () => {
    expect(quotaReasonCopy('cli_usage_only')).toBe('quotaReasonCliUsageOnly');
  });

  it('separates absence, refusal, transport and no-reader states', () => {
    expect(quotaReasonCopy('not_connected')).toBe('quotaReasonNotConnected');
    expect(quotaReasonCopy('usage_not_integrated'))
      .toBe('quotaReasonNotIntegrated');
    expect(quotaReasonCopy('network_failed')).toBe('quotaReasonNetwork');
    for (const refusal of ['unauthorized', 'entitlement', 'http_401', 'http_403']) {
      expect(quotaReasonCopy(refusal)).toBe('quotaReasonUnauthorized');
    }
  });

  it('keeps an unknown reason visible instead of hiding it', () => {
    expect(quotaReasonCopy('http_500')).toBe('quotaReasonOther');
    expect(quotaReasonCopy('shape_drift')).toBe('quotaReasonOther');
  });
});
