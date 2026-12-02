"""Producer B — assistant-message inline artifact scanner (Rust-backed)."""

from __future__ import annotations

import os
from typing import Any

from lib.artifacts.core import ALLOWED_FORMATS, ArtifactSizeError, create_artifact
from lib.artifacts.events import emit_artifact_event
from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)


def _env_int(name: str, default: int) -> int:
    try:
        v = os.environ.get(name)
        return int(v) if v else default
    except (ValueError, TypeError) as exc:
        logger.debug('[scanner] _env_int caught %s: %s', type(exc).__name__, exc)
        return default


_MIN_FENCE_BYTES = _env_int('TOFU_ARTIFACT_FENCE_MIN_BYTES', 2048)
_MIN_FENCE_LINES = _env_int('TOFU_ARTIFACT_FENCE_MIN_LINES', 80)
_MIN_DOC_BYTES = _env_int('TOFU_ARTIFACT_DOC_MIN_BYTES', 200)
_MAX_BYTES = max(0, _env_int('TOFU_ARTIFACT_SCAN_MAX_BYTES', 0))


def _limits() -> dict[str, int]:
    return {'min_fence_bytes': _MIN_FENCE_BYTES, 'min_fence_lines': _MIN_FENCE_LINES, 'min_doc_bytes': _MIN_DOC_BYTES, 'max_bytes': _MAX_BYTES}


def _log_skipped(skipped: list[dict[str, Any]]) -> None:
    for skip in skipped:
        logger.info('[Artifacts:scan] skip oversize fenced block fmt=%s size=%d cap=%d', skip['format'], skip['size'], skip['cap'])


def _lang_to_format(lang: str) -> str | None:
    return _call('art_scan_lang_to_format', {'lang': lang or ''})


def _extract_title(content: str, fmt: str) -> str:
    return _call('art_scan_extract_title', {'content': content or '', 'format': fmt or ''})


def _detect_fenced_blocks(text: str) -> list[dict[str, Any]]:
    res = _call('art_scan_detect_fenced_blocks', {'text': text or '', **_limits()})
    _log_skipped(res['skipped_oversize'])
    return res['blocks']


def _all_fence_spans(text: str) -> list[tuple[int, int]]:
    return [(s, e) for s, e in _call('art_scan_all_fence_spans', {'text': text or ''})]


def _all_inline_code_spans(text: str) -> list[tuple[int, int]]:
    return [(s, e) for s, e in _call('art_scan_all_inline_code_spans', {'text': text or ''})]


def _detect_bare_html_docs(text: str) -> list[dict[str, Any]]:
    return _call('art_scan_detect_bare_html_docs', {'text': text or '', **_limits()})


def _mask_all_code_regions(text: str) -> str:
    return text if not text else _call('art_scan_mask_code_regions', {'text': text})


def scan_message(conv_id: str, message_text: str, *, msg_id: str = '', task_id: str = '', task: dict[str, Any] | None = None) -> list[dict[str, Any]]:
    if not conv_id or not message_text or not isinstance(message_text, str):
        return []
    res = _call('art_scan_extract_candidates', {'text': message_text, **_limits()})
    _log_skipped(res['skipped_oversize'])
    candidates = res['candidates']
    if not candidates:
        return []
    created: list[dict[str, Any]] = []
    for cand in candidates:
        fmt = cand['format']
        if fmt not in ALLOWED_FORMATS:
            continue
        try:
            meta = create_artifact(conv_id=conv_id, content=cand['content'], format=fmt, source=cand['source'],
                                   source_ref=cand['source_ref'], task_id=task_id or '', msg_id=msg_id or '', title=cand['title'])
        except ArtifactSizeError as exc:
            logger.info('[Artifacts:scan] size cap rejection: %s', exc)
            continue
        except Exception as exc:
            logger.warning('[Artifacts:scan] create_artifact failed for fmt=%s: %s', fmt, exc, exc_info=True)
            continue
        created.append(meta)
        if task is not None:
            try:
                emit_artifact_event(task, meta)
            except Exception as exc:
                logger.warning('[Artifacts:scan] emit_artifact_event failed for id=%s: %s', meta.get('id', '?')[:8], exc, exc_info=True)
    if created:
        logger.info('[Artifacts:scan] conv=%s msg=%s found=%d (fence=%d doc=%d) created=%d',
                    conv_id, (msg_id or '')[:8], len(candidates), res['fence_count'], res['doc_count'], len(created))
    return created
