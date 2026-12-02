"""Multi-timepoint screenshots for motion QA (Rust-backed bounds & layout)."""

from __future__ import annotations

import io
import itertools
import os
import tempfile
import time

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['DEFAULT_PROGRESS_POINTS', 'screenshot_timeline_contact_sheet']

DEFAULT_PROGRESS_POINTS = (0.08, 0.5, 0.8, 0.94)
_MAX_SAMPLES = 12
_MAX_FRAME_PIXELS = 9_000_000
_MAX_FRAME_BYTES = 16 * 1024 * 1024


def __getattr__(name: str):
    if name in ('_SEEK_JS', '_READINESS_JS'):
        consts = _call('ds_tqa_constants')
        globals()['_SEEK_JS'], globals()['_READINESS_JS'] = consts['seek_js'], consts['readiness_js']
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def screenshot_timeline_contact_sheet(
        scene_dir: str, out_path: str | None, *, width: int = 0, height: int = 0,
        progresses=DEFAULT_PROGRESS_POINTS, settle_ms: int = 120,
        timeout_ms: int = 20000, duration_s: float | None = None,
        abort_check=None, sample_observer=None, deadline: float | None = None) -> str | bytes:
    """Capture fractions of the declared render duration, with finite bounds."""
    from PIL import Image, ImageDraw
    from playwright.sync_api import sync_playwright

    try:
        import chromium_env
        chromium_env.ensure_chromium_env(os.environ)
    except Exception as e:
        logger.debug('[TemporalQA] Chromium environment bootstrap skipped: %s', e)

    index = os.path.abspath(os.path.join(scene_dir, 'index.html'))
    plan = _call('ds_tqa_prepare_plan', {
        'index_path': index, 'width': int(width), 'height': int(height),
        'progresses': list(itertools.islice(progresses, _MAX_SAMPLES + 1)),
        'settle_ms': int(settle_ms), 'timeout_ms': int(timeout_ms),
        'duration_s_provided': duration_s is not None,
        'duration_s': float(duration_s) if duration_s is not None else None,
    }, sanitize=True)

    def check_abort():
        if abort_check is not None and abort_check():
            raise InterruptedError('timeline QA aborted')
        if deadline is not None and time.monotonic() >= deadline:
            raise TimeoutError('timeline QA deadline exhausted')

    def remaining_ms():
        check_abort()
        if deadline is None:
            return plan['timeout_ms']
        return max(1, min(plan['timeout_ms'], int((deadline - time.monotonic()) * 1000)))

    check_abort()
    frames = []
    with sync_playwright() as p:
        browser = p.chromium.launch(timeout=remaining_ms())
        try:
            page = browser.new_page(viewport={'width': plan['width'], 'height': plan['height']})
            errors = []
            page.on('pageerror', lambda error: errors.append(str(error)[:500]))
            page.goto('file://' + index, wait_until='load', timeout=remaining_ms())
            ready = _call('ds_tqa_check_readiness',
                          {'readiness': page.evaluate(plan['readiness_race_js'], remaining_ms())}, sanitize=True)
            logger.debug('[TemporalQA] render-ready: %d image(s), fonts loaded', int(ready['images']))
            for tile in plan['tiles']:
                check_abort()
                page.evaluate(plan['seek_js'], {
                    'seconds': tile['seconds'], 'duration': plan['duration_s'], 'timeout': remaining_ms(),
                })
                page.wait_for_timeout(plan['settle_ms'])
                if errors:
                    raise RuntimeError('timeline runtime failed: ' + '; '.join(errors[:3]))
                raw = page.screenshot(timeout=remaining_ms())
                if len(raw) > plan['max_frame_bytes']:
                    raise ValueError('timeline QA screenshot exceeds byte limit')
                check_abort()
                if sample_observer is not None:
                    sample_observer(page, tile['seconds'], raw)
                    check_abort()
                with Image.open(io.BytesIO(raw)) as frame:
                    frames.append(frame.convert('RGB').resize(
                        (plan['tile_w'], plan['tile_h']), Image.Resampling.LANCZOS))
        finally:
            browser.close()

    sheet = Image.new('RGB', (plan['sheet_width'], plan['sheet_height']), plan['background'])
    draw = ImageDraw.Draw(sheet)
    for frame, tile in zip(frames, plan['tiles']):
        sheet.paste(frame, (tile['x'], tile['paste_y']))
        draw.text((tile['label_x'], tile['label_y']), tile['label'], fill='white')
    if out_path is None:
        check_abort()
        buf = io.BytesIO()
        sheet.save(buf, format='PNG', optimize=True)
        check_abort()
        return buf.getvalue()
    parent = os.path.dirname(out_path) or '.'
    os.makedirs(parent, exist_ok=True)
    check_abort()
    with tempfile.NamedTemporaryFile(dir=parent, suffix='.png', delete=False) as handle:
        temporary = handle.name
    try:
        sheet.save(temporary, format='PNG', optimize=True)
        check_abort()
        os.replace(temporary, out_path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
    return out_path
