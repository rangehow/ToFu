"""Knowledge OCR in an owned helper process, never under the server's GIL."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
import sys
import tempfile

from lib.log import get_logger
from lib.runtime.owned_helper_process import run_owned_helper
from lib.runtime.pinned_helper_source import PinnedHelperSource

from . import _rust_bridge

logger = get_logger(__name__)

_OCR_WORKER = PinnedHelperSource(Path(__file__).with_name('_ocr_worker.py'))
_OCR_ENVIRONMENT_NAMES = ('TESSDATA_PREFIX',)


class OcrWorkerError(RuntimeError):
    """The OCR child failed, crashed, or returned no valid completion."""

    def __init__(self, message: str, *, error_type: str = '') -> None:
        super().__init__(message)
        self.error_type = error_type


def _completion(encoded: bytes, returncode: int) -> dict:
    completion = _rust_bridge.call_with_bytes(
        'knowledge_ocr_parse_completion', encoded, {'returncode': int(returncode)})
    for message, count in completion['failures'].items():
        logger.debug('[Knowledge] OCR pass failed %s time(s): %s', count, message)
    return completion


def _run_worker(arguments: list[str], raw: bytes,
                cancelled: Callable[[], None] | None) -> dict:
    with tempfile.TemporaryFile(mode='w+b') as source, \
            tempfile.TemporaryFile(mode='w+b') as output:
        source.write(raw)
        source.seek(0)
        returncode = run_owned_helper(
            [sys.executable, _OCR_WORKER.path(), *arguments],
            stdin=source, stdout=output,
            extra_environment_names=_OCR_ENVIRONMENT_NAMES, cancelled=cancelled)
        output.seek(0)
        encoded = output.read()
    return _completion(encoded, returncode)


def recognize_image(raw: bytes, mime_type: str, *,
                    cancelled: Callable[[], None] | None = None) -> str:
    args = _rust_bridge.call('knowledge_ocr_build_args', {
        'mode': 'image', 'mime_type': mime_type,
    })
    return _run_worker(args, raw, cancelled)['text']


def recognize_pdf(raw: bytes, *, page_limit: int | None, max_chars: int,
                  cancelled: Callable[[], None] | None = None) -> tuple[str, list[str]]:
    args = _rust_bridge.call('knowledge_ocr_build_args', {
        'mode': 'pdf', 'page_limit': page_limit, 'max_chars': int(max_chars),
    })
    completion = _run_worker(args, raw, cancelled)
    return completion['text'], completion['warnings']


__all__ = ['OcrWorkerError', 'recognize_image', 'recognize_pdf']
