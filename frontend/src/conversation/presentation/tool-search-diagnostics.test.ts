// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import type { Translator } from '../../i18n';
import en from '../../i18n/locales/en.json';
import zh from '../../i18n/locales/zh.json';
import ja from '../../i18n/locales/ja.json';
import ko from '../../i18n/locales/ko.json';
import fr from '../../i18n/locales/fr.json';
import de from '../../i18n/locales/de.json';
import ru from '../../i18n/locales/ru.json';
import { createToolSearchPresentation } from './tool-search-presentation';

const header = { iconHtml: '', queryHtml: 'query', rightControlsHtml: '<a class="ri-tool-anchor" href="#inspect">Inspect</a>' };
function translator(catalog: Record<string, string>): Translator {
  return ((key: string, params?: Record<string, unknown>) => (catalog[key] ?? key)
    .replace(/\{(\w+)\}/g, (_, name: string) => String(params?.[name] ?? ''))) as Translator;
}
function render(catalog: Record<string, string>, round: object, results: object[] = []): HTMLElement {
  const container = document.createElement('div');
  container.innerHTML = createToolSearchPresentation({ translate: translator(catalog), iconHtml: () => '' })
    .renderSearchHtml({ toolName: 'web_search', roundNum: 1, ...round }, results, header);
  return container;
}

const structured = {
  engine_ok: ['Bing'], engine_empty: ['DDG-API'],
  engine_errors: { Brave: 'credential=DO_NOT_DISPLAY', Google: 'ignored', Marginalia: 'ignored' },
  engine_error_facts: {
    Brave: { kind: 'http_status', status: 429 }, Google: { kind: 'http_status', status: 403 },
    Marginalia: { kind: 'timeout' },
  },
  engine_unavailable: { Recovery: 'recovery_pending' }, source_coverage: 'unknown',
};

describe.each([['English', en], ['中文', zh], ['日本語', ja], ['한국어', ko],
  ['Français', fr], ['Deutsch', de], ['Русский', ru]])('search receipt presentation: %s', (_language, catalog) => {
  it('shows individual structured failures, empty and candidate sources with a successful result', () => {
    const node = render(catalog, { searchDiag: structured }, [{ title: 'A result', url: 'https://example.test/a' }]);
    const text = node.textContent!;
    for (const evidence of ['Bing', 'DDG-API', 'Brave', '429', 'Google', '403', 'Marginalia', 'Recovery']) {
      expect(text).toContain(evidence);
    }
    expect(text).toContain(catalog['webSearch.results'].replace('{n}', '1').replace('{s}', ''));
    expect(text).toContain(catalog['webSearch.candidates']);
    expect(text).toContain(catalog['preview.noMatches']);
    expect(text).toContain(catalog['err.k.timeout.chip']);
    expect(text).toContain(catalog['webSearch.recoveryPending']);
    expect(text).toContain(catalog['webSearch.partial']);
    expect(text).not.toContain('DO_NOT_DISPLAY');
    expect(node.querySelector('a[href="https://example.test/a"]')?.getAttribute('rel')).toContain('noopener');
    expect(node.querySelector('.ri-tool-anchor')?.getAttribute('href')).toBe('#inspect');
    expect(node.querySelector('.ptool-results-header')?.getAttribute('aria-expanded')).toBe('false');
    expect(node.querySelector('.ptool-search-diag ul li')?.textContent).toBeTruthy();
  });

  it('keeps a clean zero, missing details, failures and unavailable probes distinct', () => {
    expect(render(catalog, { searchDiag: { reason: 'no_matches', engine_empty: ['Bing'] } }).textContent)
      .toContain(catalog['webSearch.noResults']);
    expect(render(catalog, {}).textContent).toContain(catalog['webSearch.unknown']);
    expect(render(catalog, { searchDiag: { reason: 'future_unknown' } }).textContent)
      .toContain(catalog['webSearch.unknown']);
    const failed = render(catalog, { searchDiag: { reason: 'network_error',
      engine_errors: { Brave: 'HTTP 429 private' } } }).textContent!;
    expect(failed).toContain(catalog['webSearch.failed']);
    expect(failed).toContain(catalog['webSearch.unknownFailure']);
    expect(failed).not.toContain('429');
    const partial = render(catalog, { searchDiag: { reason: 'no_matches',
      engine_empty: ['Bing'], engine_errors: { Brave: 'unknown' } } }).textContent!;
    expect(partial).toContain(catalog['webSearch.partial']);
    expect(partial).toContain(catalog['webSearch.noResults']);
    const probe = render(catalog, { searchDiag: { reason: 'partial_network_error',
      engine_unavailable: { A: 'circuit_open', B: 'recovery_cancelled', C: 'cancelled', D: 'future' } } }).textContent!;
    expect(probe).toContain(catalog['webSearch.circuitOpen']);
    expect(probe).toContain(catalog['webSearch.recoveryCancelled']);
    expect(probe).toContain(catalog['projectCoordination.status.cancelled']);
    expect(probe).toContain(catalog['mobile.depthUnavailable']);
    expect(probe).not.toContain(catalog['webSearch.recoveryPending']);
  });

  it('handles typed-only and unrelated sources without inventing a classification', () => {
    const text = render(catalog, { searchDiag: {
      engine_error_facts: { A: { kind: 'future_kind', detail: 'PRIVATE' }, B: { kind: 'http_status', status: 999 } },
      unrelated_serps: { Other: { detail: 'PRIVATE' } },
    } }, [{ title: 'answer' }]).textContent!;
    expect(text).toContain('A');
    expect(text).toContain('B');
    expect(text).toContain('Other');
    expect(text).toContain(catalog['webSearch.unknownFailure']);
    expect(text).toContain(catalog['webSearch.noEvidenceLabel']);
    expect(text).not.toContain('PRIVATE');
    expect(text).not.toContain('999');
  });

  it('does not turn a partial-coverage warning into a source failure', () => {
    const text = render(catalog, { searchDiag: {
      engine_ok: ['SearXNG'], engine_warnings: { SearXNG: ['instance_failures'] },
    } }, [{ title: 'answer' }]).textContent!;
    expect(text).toContain(catalog['webSearch.warning']);
    expect(text).not.toContain(catalog['webSearch.partial']);
  });

  it('uses the existing source budget and reports omitted diagnostics', () => {
    const engines = Array.from({ length: 33 }, (_, index) => `engine-${index}`);
    Object.defineProperty(engines, 32, { get() { throw new Error('read past the source budget'); } });
    const text = render(catalog, { searchDiag: { reason: 'no_matches', engine_empty: engines } }).textContent!;
    expect(text).toContain('engine-31');
    expect(text).toContain(catalog['toolSearch.engineLimit']);
  });

  it('attributes the only diagnostic in a multi-query receipt', () => {
    const text = render(catalog, { searchDiags: [{ query: 'failed query',
      reason: 'partial_network_error', engine_errors: { Brave: 'opaque' } }] },
      [{ title: 'answer from another query' }]).textContent!;
    expect(text).toContain('failed query');
    expect(text).toContain('Brave');
  });

  it('keeps batch query attribution and escapes or withholds untrusted data', () => {
    const node = render(catalog, { searchDiags: [
      { query: 'alpha', reason: 'partial_network_error', engine_errors: { 'bad<script>': 'SECRET' },
        engine_error_facts: { 'bad<script>': { kind: 'error', detail: 'SECRET' } } },
      { query: 'beta', reason: 'no_matches', engine_empty: ['Bing'] },
      { query: 'token=PRIVATE', reason: 'network_error', engine_errors: { 'https://key:SECRET@example.test': 'raw' } },
    ] });
    expect(node.textContent).toContain('alpha');
    expect(node.textContent).toContain('beta');
    expect(node.textContent).toContain('bad<script>');
    expect(node.querySelector('script')).toBeNull();
    expect(node.textContent).not.toContain('SECRET');
    expect(node.textContent).not.toContain('PRIVATE');
    expect(node.textContent).toContain(catalog['webSearch.sourceUnknown']);
  });
});
