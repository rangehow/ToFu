/** Lightweight, DOM-free Turn evidence ledger helpers kept in the eager bundle.
 * The heavy DOM/dialog/drawer presenter (`evidence-presenter.ts`) loads lazily
 * only when a Turn actually carries grounded sources or media.
 */
import type {
  TurnEvidenceLedger,
  TurnEvidenceSource,
  TurnProjection,
} from '../api/conversation-sync.generated';

function safeUrlQuick(value: string): string | null {
  if (typeof value !== 'string' || value.length > 2048 || !/^https?:\/\//i.test(value)
    || /[\s\u0000-\u001f\u007f\\]/u.test(value)) return null;
  try {
    const url = new URL(value);
    return (url.protocol === 'https:' || url.protocol === 'http:') && url.hostname
      && !url.username && !url.password ? url.href : null;
  } catch { return null; }
}

function cleanDomain(url: string, supplied?: string): string {
  if (supplied && supplied.trim()) {
    return supplied.trim().replace(/^www\./i, '').toLowerCase();
  }
  try {
    return new URL(url).hostname.replace(/^www\./i, '').toLowerCase();
  } catch {
    return '';
  }
}

/** Resolve canonical Turn evidence from `TurnProjection.evidenceLedger`,
 * gracefully projecting legacy `toolRounds[].results` for pre-ledger turns. */
export function resolveTurnEvidence(projection?: TurnProjection | null): TurnEvidenceLedger | null {
  if (!projection) return null;
  const ledger = projection.evidenceLedger;
  if (ledger && ledger.version === 1 && (ledger.sources.length > 0 || ledger.media.length > 0)) {
    return ledger;
  }
  const rounds = projection.toolRounds;
  if (!Array.isArray(rounds) || rounds.length === 0) return null;
  const sources: TurnEvidenceSource[] = [];
  const seenUrls = new Set<string>();
  for (const round of rounds) {
    if (!round || !Array.isArray(round.results)) continue;
    const toolName = String(round.toolName ?? '');
    if (toolName !== 'web_search' && toolName !== 'web_fetch' && toolName !== 'fetch_url') continue;
    for (const raw of round.results) {
      if (!raw || typeof raw !== 'object') continue;
      const row = raw as Readonly<Record<string, unknown>>;
      const url = typeof row.url === 'string' ? safeUrlQuick(row.url) : null;
      if (!url || seenUrls.has(url)) continue;
      seenUrls.add(url);
      const id = typeof row.sourceId === 'string' && /^S[1-9][0-9]{0,5}$/.test(row.sourceId)
        ? row.sourceId
        : `S${sources.length + 1}`;
      const domain = cleanDomain(url, typeof row.domain === 'string' ? row.domain : undefined);
      const title = typeof row.title === 'string' && row.title.trim() ? row.title.trim() : (domain || url);
      const excerpt = typeof row.snippet === 'string' && row.snippet.trim() ? row.snippet.trim() : undefined;
      const publisher = typeof row.source === 'string' && row.source.trim() ? row.source.trim() : domain || undefined;
      const published = typeof row.published === 'string' && row.published.trim() ? row.published.trim() : undefined;
      sources.push({
        id,
        url,
        ...(domain ? { domain } : {}),
        title,
        ...(publisher ? { publisher } : {}),
        ...(published ? { published } : {}),
        ...(excerpt ? { excerpt } : {}),
        ...(typeof row.fetched === 'boolean' ? { fetched: row.fetched } : {}),
      });
    }
  }
  if (sources.length === 0) return null;
  return { version: 1, sources, media: [] };
}

/** O(1)/O(N) compact signature used by `createBlockTurnContext` so text blocks
 * re-project immediately when streaming tool rounds populate `evidenceLedger`. */
export function evidenceLedgerSignature(projection?: TurnProjection | null): string {
  const ledger = projection?.evidenceLedger;
  if (ledger && ledger.version === 1) {
    const sLen = ledger.sources.length;
    const mLen = ledger.media.length;
    if (sLen === 0 && mLen === 0) return '';
    let fetchedCount = 0;
    for (let i = 0; i < sLen; i += 1) {
      if (ledger.sources[i].fetched) fetchedCount += 1;
    }
    const lastS = sLen > 0 ? ledger.sources[sLen - 1].id : '';
    const lastM = mLen > 0 ? ledger.media[mLen - 1].id : '';
    return `L1:${sLen}:${fetchedCount}:${lastS}:${mLen}:${lastM}`;
  }
  const rounds = projection?.toolRounds;
  if (!Array.isArray(rounds) || rounds.length === 0) return '';
  let webRows = 0;
  for (let i = 0; i < rounds.length; i += 1) {
    const round = rounds[i];
    if (!round || !Array.isArray(round.results)) continue;
    const name = round.toolName;
    if (name === 'web_search' || name === 'web_fetch' || name === 'fetch_url') {
      webRows += round.results.length;
    }
  }
  return webRows > 0 ? `W:${webRows}` : '';
}

let loadedDisposer: ((host: HTMLElement) => void) | null = null;
let loadedMutatedCheck: ((host: HTMLElement) => boolean) | null = null;
let loadedCurrentCheck: ((host: HTMLElement, scope: string, proseSig: string, evSig: string) => boolean) | null = null;

export function registerEvidencePresenterHooks(hooks: {
  dispose(host: HTMLElement): void;
  hasMutatedProse(host: HTMLElement): boolean;
  isInlineCurrent(host: HTMLElement, scope: string, proseSig: string, evSig: string): boolean;
}): void {
  loadedDisposer = hooks.dispose;
  loadedMutatedCheck = hooks.hasMutatedProse;
  loadedCurrentCheck = hooks.isInlineCurrent;
}

export function disposeTurnEvidenceIfLoaded(host: HTMLElement): void {
  loadedDisposer?.(host);
}

export function hasMutatedProseEvidenceIfLoaded(host: HTMLElement): boolean {
  return loadedMutatedCheck?.(host) ?? false;
}

export function isInlineEvidenceCurrentIfLoaded(
  host: HTMLElement,
  scope: string,
  proseSig: string,
  evSig: string,
): boolean {
  return loadedCurrentCheck?.(host, scope, proseSig, evSig) ?? false;
}
