import { describe, expect, it } from 'vitest';

import type { Translator } from '../../i18n';
import { createToolSearchPresentation } from './tool-search-presentation';

const marker = ((key: string, params?: Record<string, unknown>) =>
  (params
    ? `${key}(${Object.entries(params).map(([name, value]) => `${name}=${String(value)}`).join(', ')})`
    : key)) as Translator;

const header = {
  iconHtml: '<svg></svg>',
  queryHtml: 'Search tools',
  rightControlsHtml: '',
};

function render(
  payload: unknown,
  results: unknown[] = [],
  round: Record<string, unknown> = {},
): string {
  const presentation = createToolSearchPresentation({
    translate: marker,
    iconHtml: () => '',
  });
  return presentation.renderSearchHtml({
    toolName: 'search_tools',
    status: 'done',
    roundNum: 3,
    results,
    toolSearchTotal: 0,
    toolContent: JSON.stringify(payload),
    ...round,
  }, results, header);
}

describe('search_tools result notes', () => {
  it('names a tool that is already directly visible instead of claiming no match', () => {
    const html = render({
      status: 'ok',
      items: [],
      total: 0,
      already_visible: 'project_memory',
      notice: 'Tool project_memory is already available directly in this model request.',
    });
    expect(html).toContain('data-tool-search-note="already_visible"');
    expect(html).toContain('toolSearch.alreadyVisible(tool=project_memory)');
    expect(html).not.toContain('toolSearch.none');
    expect(html).not.toContain('toolSearch.found');
  });

  it('lists tools that were disclosed earlier in this task', () => {
    const html = render({
      status: 'ok',
      items: [],
      total: 0,
      already_disclosed_matches: ['browser_navigate', 'conversation_create'],
      notice: 'All matching tools were already disclosed earlier in this task.',
    });
    expect(html).toContain('data-tool-search-note="already_disclosed"');
    expect(html).toContain(
      'toolSearch.alreadyDisclosed(tools=browser_navigate, conversation_create)',
    );
    expect(html).not.toContain('toolSearch.none');
  });

  it('names missing tools alongside the matches that were found', () => {
    const matches = [{
      type: 'tool_catalog_match',
      toolName: 'conversation_tail',
      title: 'conversation_tail',
      namespace: 'core',
      snippet: '',
      arguments: [],
    }];
    const html = render({
      status: 'ok',
      total: 1,
      items: [{ name: 'conversation_tail' }],
      missing_names: ['get_conversation_status'],
      notice: "Not found in this task's catalog: get_conversation_status.",
    }, matches, { toolSearchTotal: 1 });
    expect(html).toContain('ptool-tool-search-card');
    expect(html).toContain('toolSearch.found(total=1, shown=1)');
    expect(html).toContain('data-tool-search-note="missing"');
    expect(html).toContain('toolSearch.missing(tools=get_conversation_status)');
  });

  it('names an unknown namespace with the available ones', () => {
    const html = render({
      status: 'ok',
      items: [],
      total: 0,
      namespace: 'nope',
      available_namespaces: ['browser', 'core'],
      notice: "No tool in this task's catalog lives under namespace 'nope'.",
    });
    expect(html).toContain('data-tool-search-note="unknown_namespace"');
    expect(html).toContain(
      'toolSearch.unknownNamespace(namespace=nope, namespaces=browser, core)',
    );
  });

  it('keeps the plain no-match row when the payload gives no reason', () => {
    const html = render({ status: 'ok', items: [], total: 0 });
    expect(html).toContain('toolSearch.none');
    expect(html).toContain('toolSearch.found(total=0, shown=0)');
  });

  it('escapes names and falls back to the notice text', () => {
    const html = render({
      status: 'ok',
      items: [],
      total: 0,
      already_visible: '<img src=x onerror=alert(1)>',
    });
    expect(html).not.toContain('<img');
    expect(html).toContain('&lt;img src=x onerror=alert(1)&gt;');
    const notice = render({
      status: 'ok', items: [], total: 0, notice: 'Nothing matched <script>',
    });
    expect(notice).toContain('data-tool-search-note="notice"');
    expect(notice).not.toContain('<script>');
  });
});
