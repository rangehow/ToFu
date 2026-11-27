/** Search source facts as observed at tool settlement, never a connectivity diagnosis.
 * Entry: renderSearchDiagnostics. Error strings and reason_detail are untrusted
 * and are never displayed; only typed facts and known availability codes are used.
 */
import { escapeHtmlText } from '../../html-safety';
import type { Translator } from '../../i18n';

const EMPTY: Readonly<Record<string, unknown>> = Object.freeze({});
type RecordValue = Readonly<Record<string, unknown>>;
type SourceRow = Readonly<{ name: string; status: string }>;

function record(value: unknown): RecordValue {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? value as RecordValue : EMPTY;
}

// Source identities are not provider error prose. Refuse URLs, credentials and
// control characters rather than trying to redact an arbitrary secret's value.
function safeIdentity(value: unknown): string {
  if (typeof value !== 'string' || !value.trim()
      || /[\u0000-\u001f\u007f]|https?:\/\/|[?&=]|(?:bearer|authorization|password|secret|credential|api[_ -]?key|token)|\bsk-/i.test(value)) return '';
  return value.trim();
}

function hasEntries(value: unknown): boolean {
  // Even malformed nonempty arrays prevent an unsupported all-failed claim.
  return Array.isArray(value) && value.length > 0;
}

function failureStatus(value: unknown, t: Translator): string {
  const fact = record(value);
  if (fact.kind === 'timeout') return t('err.k.timeout.chip');
  if (fact.kind === 'http_status' && typeof fact.status === 'number'
      && Number.isInteger(fact.status) && fact.status >= 100 && fact.status <= 599) {
    return fact.status === 429
      ? `${t('err.k.ratelimit.chip')} (HTTP 429)` : `HTTP ${fact.status}`;
  }
  return t('webSearch.unknownFailure');
}

function unavailableStatus(value: unknown, t: Translator): string {
  switch (value) {
    case 'recovery_pending': return t('webSearch.recoveryPending');
    case 'recovery_cancelled': return t('webSearch.recoveryCancelled');
    case 'circuit_open': return t('webSearch.circuitOpen');
    case 'cancelled': return t('projectCoordination.status.cancelled');
    case 'rate_limited': return t('err.k.ratelimit.chip');
    case 'unconfigured':
    case 'not_configured': return t('webSearch.notConfigured');
    default: return `${t('mobile.depthUnavailable')} · ${t('rich.unknown')}`;
  }
}

function sourceRows(diag: RecordValue, t: Translator, limit: number): {
  rows: SourceRow[]; omitted: boolean; consumed: number;
} {
  const errors = record(diag.engine_errors);
  const facts = record(diag.engine_error_facts);
  const unavailable = record(diag.engine_unavailable);
  const warnings = record(diag.engine_warnings);
  const groups: { entries: readonly unknown[]; status(name: string): string }[] = [
    { entries: [...new Set([...Object.keys(errors), ...Object.keys(facts)])], status: (name) => failureStatus(facts[name], t) },
    { entries: Object.keys(unavailable), status: (name) => unavailableStatus(unavailable[name], t) },
    { entries: Array.isArray(diag.engine_ok) ? diag.engine_ok : [], status: () => t('webSearch.candidates') },
    { entries: Array.isArray(diag.engine_empty) ? diag.engine_empty : [], status: () => t('preview.noMatches') },
    { entries: Object.keys(warnings), status: () => t('webSearch.warning') },
    { entries: Object.keys(record(diag.unrelated_serps)), status: () => t('webSearch.noEvidenceLabel') },
  ];
  const rows: SourceRow[] = [];
  let consumed = 0;
  let omitted = false;
  for (const group of groups) {
    for (let index = 0; index < group.entries.length; index += 1) {
      if (consumed >= limit) { omitted = true; break; }
      consumed += 1;
      const name = group.entries[index];
      if (typeof name === 'string') rows.push({ name, status: group.status(name) });
    }
  }
  return { rows, omitted, consumed };
}

function hasSourceFailures(diag: RecordValue): boolean {
  return Object.keys(record(diag.engine_errors)).length > 0
    || Object.keys(record(diag.engine_error_facts)).length > 0
    || Object.keys(record(diag.engine_unavailable)).length > 0
    || diag.deadline_hit === true || diag.reason === 'deadline'
    || diag.reason === 'partial_network_error' || diag.reason === 'exception';
}

function hasSourceProblems(diag: RecordValue): boolean {
  return hasSourceFailures(diag)
    || Object.keys(record(diag.engine_warnings)).length > 0
    || Object.keys(record(diag.unrelated_serps)).length > 0
    || diag.reason === 'unrelated_serp' || diag.reason === 'no_usable_evidence';
}

function emptySummary(diag: RecordValue, t: Translator): string {
  const reason = diag.reason;
  if (reason === 'deadline') return t('webSearch.deadline');
  if (reason === 'exception') return t('webSearch.internalError');
  if (reason === 'no_usable_evidence' || reason === 'unrelated_serp') {
    return t('webSearch.noEvidence');
  }
  if (reason === 'network_error'
      && (Object.keys(record(diag.engine_errors)).length || Object.keys(record(diag.engine_error_facts)).length)
      && !hasEntries(diag.engine_ok) && !hasEntries(diag.engine_empty)) {
    return t('webSearch.failed');
  }
  if (hasSourceFailures(diag)) return t('webSearch.partial');
  if (hasSourceProblems(diag)) return t('webSearch.warning');
  if (reason === 'no_matches') return t('webSearch.noResults');
  return t('webSearch.unknown');
}

export type SearchDiagnosticHtml = Readonly<{
  badge: string;
  badgeClassName: string;
  detailHtml: string;
}>;

/** Existing engineCount is the presentation's shared source/diagnostic bound. */
export function renderSearchDiagnostics(
  round: RecordValue, hasResults: boolean, t: Translator, engineCount: number,
): SearchDiagnosticHtml {
  const plural = Array.isArray(round.searchDiags)
    ? round.searchDiags.slice(0, engineCount).map(record).filter((item) => item !== EMPTY) : [];
  const singular = record(round.searchDiag);
  const diags = plural.length ? plural : singular !== EMPTY ? [singular] : [];
  const failures = diags.some(hasSourceFailures);
  const hasProblems = diags.some(hasSourceProblems)
    || diags.some((diag) => diag.reason === 'network_error');
  const issueSummary = failures ? t('webSearch.partial') : t('webSearch.warning');
  const summary = hasResults
    ? (hasProblems ? issueSummary : '')
    : diags.length === 1 ? emptySummary(diags[0], t)
      : diags.length && hasProblems ? issueSummary
        : diags.length && diags.every((diag) => diag.reason === 'no_matches')
          ? t('webSearch.noResults') : t('webSearch.unknown');
  const badge = !summary ? ''
    : summary === t('webSearch.noResults') ? t('preview.noMatches')
      : summary === t('webSearch.noEvidence') ? t('webSearch.noEvidenceLabel')
        : summary === t('webSearch.unknown') ? t('ri.statusUnknown')
          : summary === t('webSearch.deadline') ? t('err.k.timeout.chip')
            : summary === t('webSearch.internalError') || summary === t('webSearch.failed')
              ? t('knowledge.searchFailed') : t('webSearch.sourceIssues');
  let budget = engineCount;
  let omitted = Array.isArray(round.searchDiags) && round.searchDiags.length > plural.length;
  const groups = diags.map((diag) => {
    const sources = sourceRows(diag, t, budget);
    const visible = sources.rows;
    budget -= sources.consumed;
    omitted ||= sources.omitted;
    const query = plural.length ? safeIdentity(diag.query) : '';
    const queryHtml = query ? `<div>${escapeHtmlText(t('webSearch.query', { query }))}</div>` : '';
    const summary = plural.length > 1 && !hasResults ? `<div>${escapeHtmlText(emptySummary(diag, t))}</div>` : '';
    const list = visible.length ? `<ul>${visible.map((row) => `<li>${escapeHtmlText(
      safeIdentity(row.name) || t('webSearch.sourceUnknown'),
    )} — ${escapeHtmlText(row.status)}</li>`).join('')}</ul>` : '';
    return `${queryHtml}${summary}${list}`;
  }).join('');
  const limit = omitted ? `<div>${escapeHtmlText(t('toolSearch.engineLimit'))}</div>` : '';
  const summaryHtml = summary ? `<div>${escapeHtmlText(summary)}</div>` : '';
  const absenceHtml = !hasResults && summary !== t('webSearch.noResults')
    && summary !== t('webSearch.noEvidence') && summary !== t('webSearch.deadline')
    ? `<div>${escapeHtmlText(t('webSearch.noResults'))}</div>` : '';
  const detailHtml = summaryHtml || groups || limit
    ? `<div class="ptool-search-diag">${summaryHtml}${absenceHtml}${groups}${limit}</div>` : '';
  return { badge, badgeClassName: hasProblems && !hasResults ? 'ptool-badge-err' : 'ptool-badge-warn', detailHtml };
}
