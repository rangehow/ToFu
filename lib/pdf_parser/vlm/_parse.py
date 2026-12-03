"""lib/pdf_parser/vlm/_parse.py — Synchronous VLM PDF parsing (pure-Rust batching/cleanup)."""

import base64
from collections.abc import Callable
import sys
import threading

from lib.billing import _rust_bridge
from lib.log import get_logger
from lib.pdf_parser.images import render_pdf_pages_isolated as render_pdf_pages
from lib.pdf_parser.vlm._config import (
    _VLM_SYSTEM_PROMPT,
    _env_int,
    _get_vlm_models,
)
from lib.pdf_parser.vlm._policy import (
    vlm_call_workers,
    vlm_max_429_attempts,
)

logger = get_logger(__name__)


def _vlm_call_pages(page_images: list[bytes], page_range: str,
                    model: str, max_tokens: int = 16384, *,
                    abort_check: Callable[[], bool] | None = None,
                    max_429_attempts: int | None = None) -> str:
    from lib.llm_dispatch import smart_chat

    content = [{'type': 'text',
                'text': f'Transcribe the following PDF page(s) ({page_range}) to Markdown:'}]
    for img_bytes in page_images:
        b64 = base64.b64encode(img_bytes).decode('ascii')
        content.append({'type': 'image_url', 'image_url': {'url': f'data:image/jpeg;base64,{b64}'}})
    messages = [
        {'role': 'system', 'content': _VLM_SYSTEM_PROMPT},
        {'role': 'user', 'content': content},
    ]
    timeout = int(_rust_bridge.call('pdf_vlm_call_timeout', {'num_pages': len(page_images)}))
    text, _usage = smart_chat(
        messages=messages, max_tokens=max_tokens, temperature=0.1,
        capability='vision', model=model, timeout=timeout, abort_check=abort_check,
        max_429_attempts=(max_429_attempts if max_429_attempts is not None else vlm_max_429_attempts()),
        log_prefix=f'[PDF-VLM/{model.split("/")[-1][:20]}]', max_retries=5,
    )
    return text or ''


def vlm_parse_pdf(pdf_bytes: bytes, *,
                  model: str | None = None,
                  dpi: int = 150,
                  batch_pages: int | None = None,
                  max_workers: int | None = None,
                  max_pages: int | None = None,
                  progress_cb=None,
                  abort_check: Callable[[], bool] | None = None) -> str:
    models = [model] if model is not None else _get_vlm_models()
    if batch_pages is None:
        batch_pages = _env_int('PDF_VLM_BATCH_PAGES', 4, lo=1, hi=16)
    page_images = render_pdf_pages(
        pdf_bytes, dpi=dpi, max_pages=max_pages, spool=True, abort_check=abort_check,
    )
    try:
        return _transcribe_rendered_pages(
            page_images, models=models, batch_pages=batch_pages,
            max_workers=max_workers, progress_cb=progress_cb, abort_check=abort_check,
        )
    finally:
        close = getattr(page_images, 'close', None)
        if close is not None:
            close()


def _transcribe_rendered_pages(page_images, *, models, batch_pages, max_workers,
                               progress_cb, abort_check):
    from concurrent.futures import Future, as_completed
    from lib.observability import InstrumentedThreadPoolExecutor

    total = len(page_images)
    batches = _rust_bridge.call('pdf_vlm_plan_batches', {
        'total': total, 'batch_pages': batch_pages, 'models': list(models),
    })
    n_batches = len(batches)
    if max_workers is None:
        max_workers = _env_int('PDF_VLM_MAX_WORKERS', vlm_call_workers(), lo=1, hi=sys.maxsize)
    max_workers = max(1, int(max_workers))
    max_tokens = _env_int('PDF_VLM_MAX_TOKENS', 4096 * batch_pages, lo=2048, hi=131072)

    results: dict[int, str] = {}
    done_pages = 0
    _done_lock = threading.Lock()

    def _process_batch(idx, p_start, p_end, label, use_model):
        if abort_check is not None and abort_check():
            from lib.llm.llm_errors import AbortedError
            raise AbortedError('VLM PDF transcription aborted')
        md = _vlm_call_pages(
            page_images[p_start:p_end], label, use_model, max_tokens=max_tokens,
            abort_check=abort_check, max_429_attempts=vlm_max_429_attempts(),
        )
        return idx, _rust_bridge.call('pdf_vlm_strip_fences', {'md': md})

    with InstrumentedThreadPoolExecutor(
        max_workers=max_workers, metric_pool='vlm-parse', thread_name_prefix='vlm',
    ) as pool:
        future_map = {}
        for idx, p_start, p_end, label, batch_model in batches:
            try:
                future = pool.submit(_process_batch, idx, p_start, p_end, label, batch_model)
            except Exception as error:
                future = Future()
                future.set_exception(error)
            future_map[future] = (idx, p_start, p_end, label)

        for future in as_completed(future_map):
            idx, p_start, p_end, label = future_map[future]
            try:
                batch_idx, md = future.result()
                results[batch_idx] = md
            except Exception as exc:
                from lib.llm.llm_errors import AbortedError
                if isinstance(exc, AbortedError):
                    for pending in future_map:
                        pending.cancel()
                    raise
                logger.error('VLM parse: %s failed: %s', label, exc, exc_info=True)
                results[idx] = f'\n\n<!-- VLM error on {label}: {exc} -->\n\n'
            with _done_lock:
                done_pages += (p_end - p_start)
                snap = done_pages
            if progress_cb:
                progress_cb(snap, total)

    return '\n\n'.join(results[i] for i in range(n_batches))
