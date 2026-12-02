"""Owned background OCR for attachment images indexed before their text."""
from __future__ import annotations

from collections.abc import Callable
import threading
import time
import uuid

from lib.identity import require_user_id
from lib.log import get_logger

from . import _rust_bridge

logger = get_logger(__name__)


class _Cancelled(Exception):
    """The owner stopped while this job was running."""


def _index_asset_ocr(owner_user_id: int, asset_id: str,
                     cancelled: Callable[[], None]) -> str:
    from . import store
    from .ocr import OcrWorkerError, recognize_image
    from .repository import KnowledgeRepository

    loaded = store.read_asset(asset_id, user_id=owner_user_id)
    if loaded is None:
        return 'missing'
    row, raw = loaded
    started = time.monotonic()
    try:
        text = recognize_image(raw, str(row.get('mime_type') or ''), cancelled=cancelled)
    except OcrWorkerError as exc:
        logger.debug('[Knowledge] attachment OCR unavailable for asset %s: %s', asset_id, exc)
        return 'failed'
    if not text:
        return 'empty'
    cancelled()
    current = store.get_asset(asset_id, user_id=owner_user_id)
    if current is None:
        return 'missing'
    spec = _rust_bridge.call('knowledge_enrichment_build_asset_update', {
        'mode': 'ocr', 'user_id': owner_user_id, 'asset_id': asset_id,
        'worker_intent_id': uuid.uuid4().hex, 'row': current, 'ocr_text': text,
    }, sanitize=True, nonjson_as_null=True)
    updated = KnowledgeRepository(owner_user_id).update_asset(
        asset_id, command_id=spec['command_id'], updates=spec['updates'],
        chunk_content=spec['chunk_content'], chunk_search_text=spec['chunk_search_text'])
    if not updated:
        return 'missing'
    logger.info('[Knowledge] OCR indexed %s: %d chars in %.1fs after its receipt',
                spec['document_name'], len(text), time.monotonic() - started)
    return 'published'


class AttachmentImageOcr:
    """One carrier per accepted job; ``stop`` cancels and joins all of them."""

    def __init__(self, index: Callable[[int, str, Callable[[], None]], str] = _index_asset_ocr):
        self._index = index
        self._lock = threading.Lock()
        self._jobs: dict[tuple[int, str], threading.Thread] = {}
        self._stopping = threading.Event()
        self._counts = dict.fromkeys(
            ('accepted', 'published', 'empty', 'missing', 'failed', 'cancelled'), 0)

    def schedule(self, *, user_id: int, asset_id: str) -> bool:
        key = (require_user_id(user_id, context='attachment OCR owner'), str(asset_id))
        with self._lock:
            if self._stopping.is_set() or key in self._jobs:
                return False
            carrier = threading.Thread(
                target=self._carry, args=key, name='knowledge-attachment-ocr', daemon=True)
            self._jobs[key] = carrier
            try:
                carrier.start()
            except BaseException:
                del self._jobs[key]
                raise
            self._counts['accepted'] += 1
        return True

    def _cancelled(self) -> None:
        if self._stopping.is_set():
            raise _Cancelled()

    def _carry(self, owner_user_id: int, asset_id: str) -> None:
        outcome = 'failed'
        try:
            outcome = self._index(owner_user_id, asset_id, self._cancelled)
        except _Cancelled:
            outcome = 'cancelled'
        except Exception as exc:
            logger.warning('[Knowledge] attachment OCR for asset %s failed: %s',
                           asset_id, exc, exc_info=True)
        finally:
            with self._lock:
                self._jobs.pop((owner_user_id, asset_id), None)
                self._counts[outcome] += 1

    def stop(self, timeout: float = 2.0) -> bool:
        deadline = time.monotonic() + max(0.0, float(timeout))
        with self._lock:
            self._stopping.set()
            carriers = tuple(self._jobs.values())
        for carrier in carriers:
            carrier.join(max(0.0, deadline - time.monotonic()))
        with self._lock:
            if self._jobs or any(carrier.is_alive() for carrier in carriers):
                return False
            self._stopping.clear()
            return True

    def snapshot(self) -> dict[str, int]:
        with self._lock:
            return {'running': len(self._jobs), **self._counts}


_ATTACHMENT_OCR = AttachmentImageOcr()


def schedule_attachment_image_ocr(*, user_id: int, asset_id: str) -> bool:
    return _ATTACHMENT_OCR.schedule(user_id=user_id, asset_id=asset_id)


def stop_attachment_image_ocr(timeout: float = 2.0) -> bool:
    return _ATTACHMENT_OCR.stop(timeout)


def attachment_image_ocr_snapshot() -> dict[str, int]:
    return _ATTACHMENT_OCR.snapshot()


__all__ = [
    'AttachmentImageOcr', 'attachment_image_ocr_snapshot',
    'schedule_attachment_image_ocr', 'stop_attachment_image_ocr',
]
