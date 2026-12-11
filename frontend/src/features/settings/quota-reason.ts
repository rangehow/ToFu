/** Why a provider quota reading is missing, as a copy key.
 *
 * A coding plan shows the vendor's own meter or the reason it has none; the
 * reader's reason vocabulary is defined by the backend projection
 * (`packages/tofu-model-routing/src`, `packages/tofu-model-routing/src`). This mapping stays
 * pure so it is testable without a DOM.
 */
export type QuotaReasonCopy =
  'quotaReasonNotConnected' | 'quotaReasonUnauthorized'
  | 'quotaReasonAccountCredential' | 'quotaReasonNetwork'
  | 'quotaReasonTimeout' | 'quotaReasonReadFailed'
  | 'quotaReasonNotIntegrated' | 'quotaReasonCliUsageOnly'
  | 'quotaReasonOther';

export function quotaReasonCopy(reason: string): QuotaReasonCopy {
  switch (reason) {
    case 'not_connected': return 'quotaReasonNotConnected';
    case 'unauthorized':
    case 'entitlement':
    case 'http_401':
    case 'http_403': return 'quotaReasonUnauthorized';
    case 'account_credential_required': return 'quotaReasonAccountCredential';
    case 'network_failed':
    case 'network': return 'quotaReasonNetwork';
    case 'timeout': return 'quotaReasonTimeout';
    case 'read_failed': return 'quotaReasonReadFailed';
    case 'usage_not_integrated': return 'quotaReasonNotIntegrated';
    case 'cli_usage_only': return 'quotaReasonCliUsageOnly';
    default: return 'quotaReasonOther';
  }
}
