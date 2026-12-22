// @vitest-environment jsdom
/** Parity between `web_fetch` and `fetch_url` across display, icon, and search/fetch cards (B4). */
import { describe, expect, it } from 'vitest';
import type { Translator } from '../../i18n';
import {
  EXPLICIT_TOOL_ROUND_DISPLAY_NAMES,
  explicitToolRoundDisplay,
  isFetchToolRound,
  toolRoundDisplay,
  toolRoundIconKey,
} from './tool-round-presentation';
import { toolRoundSvg } from './tool-round-icons';
import { createToolSearchPresentation } from './tool-search-presentation';

const translate = ((key: string, params?: Record<string, unknown>) => (
  params ? `${key}:${JSON.stringify(params)}` : key
)) as Translator;

describe('web_fetch display parity with fetch_url', () => {
  it('shares explicit display metadata, predicate, icon key, and SVG with fetch_url', () => {
    expect(EXPLICIT_TOOL_ROUND_DISPLAY_NAMES).toContain('web_fetch');
    expect(explicitToolRoundDisplay('web_fetch')).toEqual(explicitToolRoundDisplay('fetch_url'));
    expect(explicitToolRoundDisplay('web_fetch')).toEqual({
      iconName: '', label: 'Fetching', color: '#34d399',
    });
    expect(toolRoundDisplay({ toolName: 'web_fetch' })).toEqual(toolRoundDisplay({ toolName: 'fetch_url' }));
    expect(isFetchToolRound({ toolName: 'web_fetch' })).toBe(true);
    expect(isFetchToolRound({ toolName: 'fetch_url' })).toBe(true);
    expect(toolRoundIconKey({ toolName: 'web_fetch' })).toBe('fetch');
    expect(toolRoundSvg({ toolName: 'web_fetch' })).toBe(toolRoundSvg({ toolName: 'fetch_url' }));
  });

  it('renders identical fetch result cards in tool-search-presentation when results are present', () => {
    const presenter = createToolSearchPresentation({ translate, iconHtml: name => `<i data-i="${name}"></i>` });
    const header = { iconHtml: '<svg></svg>', queryHtml: 'https://example.com', rightControlsHtml: '' };
    const results = [{
      url: 'https://example.com/guide',
      title: 'Guide',
      snippet: 'Fetched snippet',
      source: 'Web',
      fetched: true,
      fetchedChars: 4200,
    }];
    const fetchUrlHtml = presenter.renderSearchHtml({ toolName: 'fetch_url', roundNum: 1, status: 'done' }, results, header);
    const webFetchHtml = presenter.renderSearchHtml({ toolName: 'web_fetch', roundNum: 1, status: 'done' }, results, header);
    expect(webFetchHtml).toBe(fetchUrlHtml);
    expect(webFetchHtml).toContain('ptool-results-block');
    expect(webFetchHtml).toContain('https://example.com/guide');
    expect(webFetchHtml).toContain('4k chars');
  });

  it('defers to generic result/approval rendering when fetch round has toolContent/snapshot but no structured results', () => {
    const presenter = createToolSearchPresentation({ translate, iconHtml: () => '' });
    const header = { iconHtml: '', queryHtml: 'https://example.com', rightControlsHtml: '' };
    for (const toolName of ['web_fetch', 'fetch_url']) {
      expect(presenter.renderSearchHtml({
        toolName, roundNum: 1, status: 'done', toolContent: 'Fetched body text',
      }, [], header)).toBe('');
      expect(presenter.renderSearchHtml({
        toolName, roundNum: 1, status: 'done', _snapshotToolResult: { preview: 'Preview', chars: 5000 },
      }, [], header)).toBe('');
      // Truly empty fetch rounds with no results and no content still show no results.
      expect(presenter.renderSearchHtml({
        toolName, roundNum: 1, status: 'done',
      }, [], header)).toContain('no results');
    }
  });
});

describe('modern filesystem and git tool icons', () => {
  it('assigns dedicated non-generic icons to read_file, list_files, glob, git_*, delete_file, move_file, apply_patch', () => {
    const genericSvg = toolRoundSvg({ toolName: 'unknown_custom_tool' });
    for (const [toolName, expectedKey] of [
      ['read_file', 'file'],
      ['list_files', 'folder'],
      ['glob', 'find'],
      ['apply_patch', 'diff'],
      ['delete_file', 'delete'],
      ['move_file', 'move'],
      ['git_status', 'git'],
      ['git_diff', 'git'],
      ['git_log', 'git'],
      ['code_symbols', 'code'],
      ['poll', 'poll'],
      ['kill', 'kill'],
    ] as const) {
      expect(toolRoundIconKey({ toolName })).toBe(expectedKey);
      expect(toolRoundSvg({ toolName })).not.toBe(genericSvg);
    }
  });
});
