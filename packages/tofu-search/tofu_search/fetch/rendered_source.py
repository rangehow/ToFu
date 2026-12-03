"""Read a bounded rendered DOM through the ordinary source-extraction owner."""

import time

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.config import get_config
from tofu_search.fetch._async_browser_runtime import run_browser_blocking
from tofu_search.fetch.html_extract import extract_html_text
from tofu_search.fetch.html_rendering import PRIMARY_SELECTORS
from tofu_search.fetch.utils import _looks_like_spa_shell
from tofu_search.log import get_logger

logger = get_logger(__name__)

_SCRIPTS = _rb.call('fetch_ops', {
    'action': 'rendered_source_scripts',
    'primary_selectors': list(PRIMARY_SELECTORS),
})
RENDERED_TEXT_LENGTH = _SCRIPTS['rendered_text_length']
RENDERED_READY = _SCRIPTS['rendered_ready']
_RENDERED_HTML = _SCRIPTS['rendered_html']


async def wait_for_rendered_source(page, *, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return
    try:
        await page.wait_for_function(RENDERED_READY, timeout=min(remaining, 12) * 1000)
    except Exception:
        logger.debug('Primary content readiness did not complete', exc_info=True)
    previous, stable = 0, 0
    for _ in range(8):
        if time.monotonic() >= deadline:
            break
        try:
            length = await page.evaluate(RENDERED_TEXT_LENGTH)
        except Exception:
            break
        if length == previous and length > 0:
            stable += 1
            if stable >= 2:
                break
        else:
            stable = 0
        previous = length
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        await page.wait_for_timeout(min(remaining * 1000, 500))


def _extract_snapshot(html, max_chars, url):
    scope = {}
    text = extract_html_text(html, max_chars or 0, url=url, scope=scope)
    if _looks_like_spa_shell(html, scope.get('document_text', text), signals=scope.get('rendering')):
        return None
    return text


async def extract_rendered_source(page, max_chars, url, *, document=None):
    if document is not None and not document.allows_source:
        return None
    generation = document.generation if document is not None else None
    snapshot = await page.evaluate(_RENDERED_HTML, {
        'maxSourceChars': max(1, int(get_config().fetch_max_bytes)),
    })
    if not isinstance(snapshot, dict) or not isinstance(snapshot.get('html'), str):
        return None
    text = await run_browser_blocking(_extract_snapshot, snapshot['html'], max_chars, url)
    if document is not None and (not document.allows_source or document.generation != generation):
        return None
    if text and snapshot.get('truncated') and not text.endswith('\n[…truncated]'):
        text += '\n[…truncated]'
    return text or None
