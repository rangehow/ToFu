"""lib/motion_video/_fill.py — vertical-fill gate (Rust-backed metrics/findings; thin Playwright I/O)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.slides._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['check_composition_fill', 'measure_fill', 'findings_for_fill',
           'MIN_VERTICAL_SPAN', 'MAX_BOTTOM_DEAD_BAND']

MIN_VERTICAL_SPAN = 0.60
MAX_BOTTOM_DEAD_BAND = 0.28


def _frame_size(html: str) -> tuple[int, int]:
    w, h = _rust_call('motion_fill_frame_size', {'html': html or ''})
    return int(w), int(h)


def measure_fill(html: str, *, timeout_ms: int = 20000) -> dict | None:
    """Measure one composition's vertical fill in a real headless browser."""
    import tempfile

    try:
        from playwright.sync_api import sync_playwright
    except Exception as e:
        logger.info('[MotionVideo] fill gate unavailable (playwright): %s', e)
        return None

    try:
        import chromium_env
        chromium_env.ensure_chromium_env(os.environ)
    except Exception as e:
        logger.debug('[MotionVideo] chromium_env shim unavailable: %s', e)

    width, height = _frame_size(html)
    measure_js = str(_rust_call('motion_fill_measure_js', {}))
    tmp_path = ''
    try:
        with tempfile.NamedTemporaryFile('w', suffix='.html', delete=False,
                                         encoding='utf-8') as fh:
            fh.write(html)
            tmp_path = fh.name
        with sync_playwright() as p:
            browser = p.chromium.launch()
            try:
                page = browser.new_page(
                    viewport={'width': width, 'height': height})
                page.goto('file://' + tmp_path, wait_until='load',
                          timeout=timeout_ms)
                page.wait_for_timeout(350)
                page.evaluate(
                    '() => { const t = window.__timelines || {};'
                    ' for (const k in t) { try { t[k].progress(1).pause(); }'
                    ' catch (e) {} } }')
                page.wait_for_timeout(150)
                raw = page.evaluate(measure_js)
            finally:
                browser.close()
    except Exception as e:
        logger.info('[MotionVideo] fill measurement failed: %s', e)
        return None
    finally:
        if tmp_path:
            try:
                os.unlink(tmp_path)
            except OSError as e:
                logger.debug('fill: temp cleanup failed: %s', e)

    if not raw:
        return None
    return _rust_call('motion_fill_compute_metrics', {'raw': raw})


def findings_for_fill(m: dict | None) -> list[str]:
    """Turn a :func:`measure_fill` result into findings. Pure — no browser."""
    return list(_rust_call('motion_fill_findings', {'metrics': m}))


def check_composition_fill(html: str, *, timeout_ms: int = 20000) -> list[str]:
    """Reject a composition that leaves most of a tall frame empty."""
    return findings_for_fill(measure_fill(html, timeout_ms=timeout_ms))
