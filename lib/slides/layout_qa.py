"""Deterministic, browser-grounded text layout QA for PPTD decks (single-path pure Rust)."""

from __future__ import annotations

import os
import tempfile

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call
from lib.slides.pptd import Deck
from lib.slides.render_html import render_page_html

logger = get_logger(__name__)

__all__ = ['inspect_deck_layout', 'findings_text', 'relayout_repairs',
           'line_break_repairs', 'apply_relayout']

_CACHED_MEASURE_JS: str | None = None


def _measure_js() -> str:
    global _CACHED_MEASURE_JS
    if _CACHED_MEASURE_JS is None:
        _CACHED_MEASURE_JS = str(_rust_call('slides_layout_measure_js'))
    return _CACHED_MEASURE_JS


def _heading_ids(page) -> list[str]:
    return list(_rust_call('slides_layout_heading_ids', {
        'elements': list(getattr(page, 'elements', None) or []),
    }, sanitize=True))


def _page_findings(records: list, page_index: int, *, tolerance: float = 1.5,
                   occluders: list | None = None, shapes: list | None = None,
                   graphics: list | None = None, charts: list | None = None,
                   page_background: str = '',
                   targets: list | None = None) -> list:
    return list(_rust_call('slides_layout_page_findings', {
        'records': list(records or []),
        'page_index': int(page_index),
        'tolerance': float(tolerance),
        'occluders': list(occluders or []),
        'shapes': list(shapes or []),
        'graphics': list(graphics or []),
        'charts': list(charts or []),
        'page_background': str(page_background or ''),
        'targets': list(targets or []),
    }, sanitize=True))


def _contrast_shortfall(colour: str, background: str, size: float,
                        bold: bool) -> tuple | None:
    res = _rust_call('slides_layout_contrast_shortfall', {
        'colour': colour,
        'background': background,
        'size': float(size),
        'bold': bool(bold),
    }, sanitize=True)
    return None if res is None else (float(res[0]), float(res[1]))


def _cell_contrast(cells: list, page_index: int) -> list:
    return list(_rust_call('slides_layout_cell_contrast', {
        'cells': list(cells or []),
        'page_index': int(page_index),
    }, sanitize=True))


def _table_overflow(tables: list, page_index: int, tolerance: float) -> list:
    return list(_rust_call('slides_layout_table_overflow', {
        'tables': list(tables or []),
        'page_index': int(page_index),
        'tolerance': float(tolerance),
    }, sanitize=True))


def _text_over_table(records: list, tables: list, page_index: int,
                     tolerance: float) -> list:
    return list(_rust_call('slides_layout_text_over_table', {
        'records': list(records or []),
        'tables': list(tables or []),
        'page_index': int(page_index),
        'tolerance': float(tolerance),
    }, sanitize=True))


def _sketched_plots(page_data, page_index: int) -> list:
    return list(_rust_call('slides_layout_sketched_plots', {
        'page_data': page_data,
        'page_index': int(page_index),
    }, sanitize=True))


def _page_line_breaks(records: list, page_index: int) -> list:
    return list(_rust_call('slides_layout_page_line_breaks', {
        'records': list(records or []),
        'page_index': int(page_index),
    }, sanitize=True))


def _with_line_breaks(text: str, counts: list[int]) -> str:
    return str(_rust_call('slides_layout_with_line_breaks', {
        'text': str(text or ''),
        'counts': [int(c) for c in counts],
    }))


def line_break_repairs(page_data: dict, breaks: list) -> dict:
    """Re-break each badly broken text so its lines break cleanly."""
    return dict(_rust_call('slides_layout_line_break_repairs', {
        'page_data': page_data or {},
        'breaks': list(breaks or []),
    }, sanitize=True))


def relayout_repairs(page_data: dict, findings: list, *,
                     page_height: int, move: str = 'lower') -> dict:
    """Compute non-destructive geometry/contrast repairs for measured findings."""
    return dict(_rust_call('slides_layout_relayout_repairs', {
        'page_data': page_data or {},
        'findings': list(findings or []),
        'page_height': int(page_height),
        'move_dir': str(move or 'lower'),
    }, sanitize=True))


def apply_relayout(page_data: dict, repairs: dict) -> None:
    """Write ``relayout_repairs`` output into the page's elements in place."""
    updated = _rust_call('slides_layout_apply_relayout', {
        'page_data': page_data or {},
        'repairs': dict(repairs or {}),
    }, sanitize=True)
    orig_els = page_data.get('elements')
    new_els = updated.get('elements')
    if (isinstance(orig_els, list) and isinstance(new_els, list)
            and len(orig_els) == len(new_els)):
        for orig, new in zip(orig_els, new_els):
            if isinstance(orig, dict) and isinstance(new, dict):
                orig_content = orig.get('content')
                new_content = new.get('content')
                if isinstance(orig_content, dict) and isinstance(new_content, dict):
                    orig_content.clear()
                    orig_content.update(new_content)
                    orig.update({k: v for k, v in new.items() if k != 'content'})
                else:
                    orig.clear()
                    orig.update(new)
    else:
        page_data.clear()
        page_data.update(updated)


def findings_text(findings: list, page_data: dict | None = None) -> str:
    """Layout findings as measured, actionable instructions for the author."""
    return str(_rust_call('slides_layout_findings_text', {
        'findings': list(findings or []),
        'page_data': page_data,
    }, sanitize=True))


def inspect_deck_layout(deck: Deck, *, timeout_ms: int = 20000,
                        tolerance: float = 1.5, page_indexes=None,
                        abort_check=None) -> dict:
    """Inspect every page with one Chromium session; all analysis runs in Rust."""
    from lib.slides.render_png import _render_contract, _settle_render_page
    _, timeout_ms = _render_contract(deck, 1, timeout_ms)
    indexes = tuple(range(len(deck.pages)) if page_indexes is None else page_indexes)
    if len(indexes) > 64 or any(not isinstance(i, int) or not 0 <= i < len(deck.pages)
                               for i in indexes):
        raise ValueError('layout QA page selection exceeds the finite limit')

    def check_abort():
        if abort_check is not None and abort_check():
            raise InterruptedError('slide layout QA aborted')

    check_abort()
    try:
        from playwright.sync_api import sync_playwright
        try:
            import chromium_env
            chromium_env.ensure_chromium_env(os.environ)
        except Exception as exc:
            logger.debug('[Slides:layout-qa] chromium shim unavailable: %s',
                         exc)
    except Exception as exc:
        logger.debug('[Slides:layout-qa] Playwright unavailable: %s', exc)
        return {'ran': False, 'ok': False, 'reason': str(exc), 'pages': [],
                'findings': []}

    measure_js = _measure_js()
    page_results = []
    all_findings = []
    all_breaks = []
    try:
        with tempfile.TemporaryDirectory(prefix='tofu-slide-layout-') as tmpdir:
            with sync_playwright() as playwright:
                browser = playwright.chromium.launch()
                try:
                    browser_page = browser.new_page(
                        viewport={'width': deck.width, 'height': deck.height})
                    for index in indexes:
                        check_abort()
                        slide_page = deck.pages[index]
                        html_path = os.path.join(tmpdir, f'{index + 1:02d}.html')
                        html = render_page_html(deck, slide_page,
                                                page_index=index)
                        with open(html_path, 'w', encoding='utf-8') as fh:
                            fh.write(html)
                        browser_page.goto('file://' + html_path,
                                          wait_until='load',
                                          timeout=timeout_ms)
                        browser_page.evaluate(
                            "limit => Promise.race([document.fonts.ready.then(() => true), "
                            "new Promise((_, reject) => setTimeout(() => "
                            "reject(new Error('slide fonts readiness timed out')), limit))])",
                            timeout_ms)
                        _settle_render_page(browser_page, timeout_ms)
                        measurement = browser_page.evaluate(
                            measure_js, _heading_ids(slide_page))
                        page_res = _rust_call('slides_layout_analyze_measurement', {
                            'measurement': measurement,
                            'page_raw': slide_page.raw,
                            'page_index': index,
                            'tolerance': float(tolerance),
                        }, sanitize=True)
                        page_results.append(page_res)
                        all_findings.extend(page_res.get('findings') or [])
                        all_breaks.extend(page_res.get('line_breaks') or [])
                finally:
                    browser.close()
    except InterruptedError:
        raise
    except Exception as exc:
        logger.warning('[Slides:layout-qa] skipped after browser failure: %s',
                       exc)
        return {'ran': False, 'ok': False, 'reason': str(exc), 'pages': [],
                'findings': []}
    logger.info('[Slides:layout-qa] %d page(s), %d finding(s)',
                len(page_results), len(all_findings))
    return {'ran': True, 'ok': not all_findings, 'pages': page_results,
            'findings': all_findings, 'line_breaks': all_breaks}
