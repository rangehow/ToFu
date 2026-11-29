"""Real Chromium visibility for search diagnostics (synthetic source receipts)."""
from __future__ import annotations

import json

import pytest

from tests._runtime_sections import native_module_path
from tests.support.frontend_visual import ROOT

pytestmark = pytest.mark.visual
pytest_plugins = ('tests.support.frontend_visual',)


@pytest.mark.parametrize('width,language', [(1280, 'en'), (390, 'zh')])
def test_search_source_facts_are_visible_and_readable(frontend_visual_page, width, language):
    from playwright.sync_api import expect

    rows = [
        {'toolName': 'web_search', 'roundNum': 1, 'status': 'done', 'query': 'quasar',
         'results': [{'title': 'Synthetic result', 'url': 'https://example.test/a'}],
         'searchDiag': {
             'engine_ok': ['Bing'], 'engine_empty': ['DDG-API'],
             'engine_errors': {'Brave': 'token=DO_NOT_DISPLAY', 'Google': 'ignored'},
             'engine_error_facts': {'Brave': {'kind': 'http_status', 'status': 429},
                                    'Google': {'kind': 'http_status', 'status': 403}},
             'engine_unavailable': {'Marginalia': 'recovery_pending'}}},
        {'toolName': 'web_search', 'roundNum': 2, 'status': 'done', 'query': 'unknown', 'results': []},
        {'toolName': 'web_search', 'roundNum': 3, 'status': 'done', 'query': 'empty', 'results': [],
         'searchDiag': {'reason': 'no_matches', 'engine_empty': ['DDG-API']}},
    ]
    page = frontend_visual_page
    page.set_viewport_size({'width': width, 'height': 1000})
    page.evaluate('(rows) => localStorage.setItem("web-search-fixture", JSON.stringify(rows))', rows)
    owner = native_module_path('.native/web-search-diagnostic-visual.js', ROOT /
                               'frontend/src/conversation/presentation/tool-search-presentation.ts')
    messages = json.loads((ROOT / 'frontend/src/i18n/locales' / f'{language}.json').read_text())
    for iteration in range(2):
        page.add_style_tag(content='body{display:block;overflow:auto;height:auto}'
                                   '#fixture{max-width:960px;margin:24px auto;padding:0 16px}')
        page.add_script_tag(path=owner)
        page.evaluate(r'''messages=>{
          const translate=(key,params)=>String(messages[key]||key).replace(
            /\{(\w+)\}/g,(_,name)=>String(params?.[name]??''));
          const owner=createToolSearchPresentation({translate,iconHtml:()=>''});
          document.body.innerHTML='<main id="fixture"></main>';
          document.getElementById('fixture').innerHTML=JSON.parse(localStorage.getItem('web-search-fixture'))
            .map(row=>owner.renderSearchHtml(row,row.results,{iconHtml:'',queryHtml:row.query,
              rightControlsHtml:'<a class="ri-tool-anchor" href="#inspect">Inspect</a>'})).join('');
        }''', messages)
        diagnostic = page.locator('.ptool-results-block > .ptool-search-diag')
        expect(diagnostic).to_be_visible()
        for text in ['Bing', 'Brave', '429', 'Google', '403', 'Marginalia', 'DDG-API',
                     messages['webSearch.recoveryPending'], messages['webSearch.partial']]:
            expect(diagnostic).to_contain_text(text)
        expect(page.locator('body')).to_contain_text(messages['webSearch.unknown'])
        expect(page.locator('body')).to_contain_text(messages['webSearch.noResults'])
        expect(page.locator('body')).not_to_contain_text('DO_NOT_DISPLAY')
        expect(diagnostic.locator('li')).to_have_count(5)
        header = page.locator('.ptool-results-header')
        expect(header).to_have_attribute('role', 'button')
        expect(header).to_have_attribute('aria-expanded', 'false')
        expect(page.locator('.ri-tool-anchor').first).to_have_attribute('href', '#inspect')
        assert page.evaluate('document.documentElement.scrollWidth <= document.documentElement.clientWidth')
        if iteration == 0:
            page.reload(wait_until='load')
