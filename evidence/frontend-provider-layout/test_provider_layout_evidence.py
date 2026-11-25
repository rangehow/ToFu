"""One-off real-browser evidence for the provider model-card layout fix.

Run from the worktree with the shared test plugin:
    TOFU_E2E_EXECUTABLE_PATH=/usr/local/bin/chrome-headless-shell \
    PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q -s -p tests.conftest \
        evidence/frontend-provider-layout/test_provider_layout_evidence.py
"""

from copy import deepcopy
import json
from pathlib import Path

import pytest

from lib.model_routing import normalize_document
from tests.model_routing.test_model_routing_contract import _full_document
from tests.visual.test_visual_surfaces import _invoke_action, _wait_ready

pytestmark = [pytest.mark.visual, pytest.mark.slow]

EVIDENCE_DIR = Path(__file__).resolve().parent
MODELS = (
    ('gpt-6.1-sol', 500_000, '2026-09-29'),
    ('gpt-6.1-terra', 500_000, '2026-10-26'),
    ('gpt-6.2-astra', 272_000, '2026-11-17'),
)


def _document():
    document = _full_document()
    document['providers'] = [dict(document['providers'][0],
        provider_id='chatgpt-subscription', name='ChatGPT 订阅', brand='oauth')]
    document['provider_accesses'] = [dict(document['provider_accesses'][0],
        provider_id='chatgpt-subscription')]
    document['connections'] = [dict(document['connections'][0],
        base_url='https://chatgpt.com/backend-api/codex')]
    document['credentials'] = [document['credentials'][0]]
    document['creators'] = [{'creator_id': 'openai', 'name': 'OpenAI'}]
    refs = [{'creator_id': 'openai', 'model_id': model_id}
        for model_id, _, _ in MODELS]
    document['credentials'][0]['authorization']['models'] = deepcopy(refs)
    document['models'] = [{
        'creator_id': 'openai', 'model_id': model_id,
        'display_name': model_id,
        'capabilities': ['text', 'thinking', 'vision'],
        'context_window': context_window, 'release_date': release_date,
        'quality_rank': 100 - index,
    } for index, (model_id, context_window, release_date) in enumerate(MODELS)]
    document['offerings'] = [{
        'offering_id': 'offering-' + ref['model_id'],
        'provider_access_id': 'access-a',
        'identity_state': 'confirmed', 'model': ref,
        'enabled': True, 'capabilities': ['text', 'thinking', 'vision'],
        'context_window': MODELS[index][1], 'priority': index,
        'actual_pricing': {'input': 2, 'output': 6, 'currency': 'USD',
            'unit': 'per_million_tokens'},
    } for index, ref in enumerate(refs)]
    document['deployments'] = [{
        'deployment_id': 'deployment-' + ref['model_id'],
        'offering_id': 'offering-' + ref['model_id'],
        'connection_id': 'connection-a', 'wire_model_id': ref['model_id'],
        'enabled': True, 'identity_confidence': 'high',
        'probe_status': 'unprobed', 'priority': index,
    } for index, ref in enumerate(refs)]
    document['revision'] = 1
    return normalize_document(document)


_MEASURE = r"""() => {
  const rect = (node) => {
    const r = node.getBoundingClientRect();
    return {left: r.left, right: r.right, top: r.top, bottom: r.bottom,
      width: r.width, height: r.height};
  };
  const intersects = (a, b) =>
    Math.max(a.left, b.left) < Math.min(a.right, b.right) - 0.5 &&
    Math.max(a.top, b.top) < Math.min(a.bottom, b.bottom) - 0.5;
  const rows = [...document.querySelectorAll('.stg-mx-row.is-logical')];
  const violations = [];
  const widths = [];
  const toggleLefts = [];
  const idLefts = [];
  const badgeLefts = [];
  for (const row of rows) {
    const card = row.querySelector('.stg-mx-model-card');
    const cell = row.querySelector('.stg-mx-model');
    const toggle = row.querySelector('.stg-mx-gtoggle');
    if (!card || !cell || !toggle) {
      violations.push('missing card or toggle');
      continue;
    }
    const cardBox = rect(card);
    const cellBox = rect(cell);
    widths.push(cardBox.width);
    toggleLefts.push(rect(toggle).left);
    const mid = row.querySelector('.stg-mx-identity .stg-mx-mid');
    const firstBadge = row.querySelector('.stg-mx-badges > *');
    if (mid) idLefts.push(rect(mid).left);
    if (firstBadge) badgeLefts.push(rect(firstBadge).left);
    const parts = [
      ...row.querySelectorAll('.stg-mx-identity > *'),
      ...row.querySelectorAll('.stg-mx-badges > *'),
      ...row.querySelectorAll('.stg-mx-meta > *'),
      row.querySelector('.stg-mx-rowacts'),
    ].filter(Boolean);
    const boxes = parts.map(rect);
    for (let i = 0; i < boxes.length; i++) {
      const isActions = parts[i].classList.contains('stg-mx-rowacts');
      const bounds = isActions ? cellBox : cardBox;
      if (boxes[i].left < bounds.left - 1 || boxes[i].right > bounds.right + 1)
        violations.push('part outside ' + (isActions ? 'cell' : 'card') + ': ' + parts[i].className);
      for (let j = i + 1; j < boxes.length; j++) {
        if (intersects(boxes[i], boxes[j]))
          violations.push('overlap: ' + parts[i].className + ' / ' + parts[j].className);
      }
    }
    if (card.scrollWidth > card.clientWidth + 1)
      violations.push('card horizontal overflow');
  }
  if (rows.length !== 3) violations.push('expected three model root rows');
  if (toggleLefts.length && Math.max(...toggleLefts) - Math.min(...toggleLefts) > 1)
    violations.push('toggles are not aligned');
  if (idLefts.length && Math.max(...idLefts) - Math.min(...idLefts) > 1)
    violations.push('model ids are not aligned');
  if (badgeLefts.length && Math.max(...badgeLefts) - Math.min(...badgeLefts) > 1)
    violations.push('badges are not aligned');
  if (widths.length && Math.max(...widths) - Math.min(...widths) > 1)
    violations.push('model cards are not the same width');
  if (document.documentElement.scrollWidth > innerWidth + 1)
    violations.push('document horizontal overflow');
  return {
    viewport: [innerWidth, innerHeight],
    documentScrollWidth: document.documentElement.scrollWidth,
    rows: rows.length, cardWidths: widths, toggleLefts, idLefts, badgeLefts,
    longNameTitle: rows.length === 3
      ? rows[2].querySelector('.stg-mx-identity .stg-mx-mid').title : '',
    violations,
  };
}"""


def _open_provider_settings(page, document, live_server):
    page.route('**/api/v4/model-routing', lambda route: route.fulfill(json={
        'ok': True, 'revision': document['revision'], 'model_routing': document}))
    page.route('**/probe-cells/status', lambda route: route.fulfill(
        json={'ok': True, 'status': 'none'}))
    page.add_locator_handler(page.locator('#obCloseX'), lambda locator: locator.click())
    page.goto(live_server, wait_until='domcontentloaded')
    _wait_ready(page)
    _invoke_action(page, 'openSettings')
    _invoke_action(page, 'switchSettingsTab', 'api')
    card = page.locator('.stg-provider-card-v2[data-provider-id="chatgpt-subscription"]')
    card.wait_for(state='visible')
    if page.locator('#obCloseX').is_visible():
        page.locator('#obCloseX').click()
    if not card.evaluate('(node) => node.open'):
        card.locator(':scope > summary').click()
    row = card.locator('.stg-mx-row.is-logical').first
    row.wait_for(state='visible')
    row.scroll_into_view_if_needed()
    page.wait_for_timeout(150)


def test_provider_settings_layout_at_owner_and_narrow_viewports(browser, live_server):
    document = _document()
    context = browser.new_context(
        viewport={'width': 856, 'height': 710}, device_scale_factor=2)
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)))
    _open_provider_settings(page, document, live_server)

    owner_metrics = page.evaluate(_MEASURE)
    assert not owner_metrics['violations'], owner_metrics
    owner_path = EVIDENCE_DIR / 'provider-settings-after-856x710.png'
    page.screenshot(path=str(owner_path), animations='disabled')
    owner_matrix_path = EVIDENCE_DIR / 'provider-settings-after-856x710-matrix.png'
    page.locator('.stg-matrix').screenshot(
        path=str(owner_matrix_path), animations='disabled')

    page.set_viewport_size({'width': 390, 'height': 844})
    page.wait_for_timeout(250)
    narrow_metrics = page.evaluate(_MEASURE)
    assert not narrow_metrics['violations'], narrow_metrics

    long_name = 'gpt-6.2-astra-2026-11-17-preview-with-a-very-long-request-name'
    page.evaluate("""(value) => {
      const row = document.querySelectorAll('.stg-mx-row.is-logical')[2];
      const mid = row.querySelector('.stg-mx-identity .stg-mx-mid');
      mid.textContent = value;
      mid.title = value;
    }""", long_name)
    page.wait_for_timeout(150)
    long_metrics = page.evaluate(_MEASURE)
    assert not long_metrics['violations'], long_metrics
    assert long_metrics['longNameTitle'] == long_name
    long_name_ellipsized = page.evaluate("""() => {
      const mid = document.querySelectorAll('.stg-mx-row.is-logical')[2]
        .querySelector('.stg-mx-identity .stg-mx-mid');
      return mid.scrollWidth > mid.clientWidth + 1;
    }""")
    assert long_name_ellipsized, long_metrics
    page.locator('.stg-mx-row.is-logical').nth(2).scroll_into_view_if_needed()
    narrow_path = EVIDENCE_DIR / 'provider-settings-after-390x844.png'
    page.screenshot(path=str(narrow_path), animations='disabled')
    narrow_matrix_path = EVIDENCE_DIR / 'provider-settings-after-390x844-matrix.png'
    page.locator('.stg-matrix').screenshot(
        path=str(narrow_matrix_path), animations='disabled')
    assert not errors, errors

    result = {'owner': owner_metrics, 'narrow': narrow_metrics,
      'narrowWithLongName': long_metrics,
      'longNameEllipsized': long_name_ellipsized,
      'screenshots': [str(owner_path), str(owner_matrix_path),
        str(narrow_path), str(narrow_matrix_path)]}
    (EVIDENCE_DIR / 'layout-geometry.json').write_text(
        json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(result, indent=2))
    context.close()
