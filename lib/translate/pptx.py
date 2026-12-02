"""PPTX file translation (formatting-preserving)."""

import os

from lib.knowledge import _rust_bridge
from lib.log import get_logger, task_log_tag

logger = get_logger(__name__)
_call = _rust_bridge.call

try:
    from lib.runtime.runtime_paths import uploads_root as _uploads_root
    _PPTX_UPLOAD_DIR = os.path.join(_uploads_root(), 'pptx')
except Exception as _rp_e:  # pragma: no cover — defensive
    logger.debug('[PPTX-Translate] uploads_root() unavailable, using in-tree: %s', _rp_e)
    _PPTX_UPLOAD_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), 'uploads', 'pptx')
_MAX_PPTX_BYTES = 50 * 1024 * 1024


def _ensure_pptx_upload_dir():
    os.makedirs(_PPTX_UPLOAD_DIR, exist_ok=True)


def _do_translate_pptx(task_id, input_path, filename, target, source):
    from .engine import _translate_one_chunk
    from .prompt import _build_translate_prompt
    from .runtime._state import _translate_runtime

    task = _translate_runtime.get(task_id)
    if not task:
        return
    system_prompt = _build_translate_prompt(target, source)
    plan = _call('translate_pptx_output_plan', {'filename': filename, 'task_id': task_id, 'upload_dir': _PPTX_UPLOAD_DIR})

    def _translate_segment(text):
        if not text or not text.strip():
            return text
        return _translate_one_chunk(
            text, system_prompt, chunk_label=plan['chunk_label'], source=source, target=target, abort_check=task['abort_event'].is_set,
        )[0]

    def _progress_cb(current, total, _status_msg):
        prog = _call('translate_pptx_progress_payload', {'current': current, 'total': total})
        if _translate_runtime.update_fields(task_id, fields=prog['fields'], only_if_status='running'):
            _translate_runtime.append_event(task_id, prog['event'])

    try:
        from lib.pptx_translator import translate_pptx
        result = translate_pptx(input_path, plan['output_path'], translate_fn=_translate_segment, progress_fn=_progress_cb)
        payload = _call('translate_pptx_result_payload', {
            'output_filename': plan['output_filename'], 'download_url': plan['download_url'],
            'filename': filename, 'task_tag': task_log_tag(task_id), 'result': result,
        })
        if not payload['ok']:
            from lib.error_envelope import make_envelope as _make_env
            a = payload['envelope_args']
            _translate_runtime.finish(task_id, error=_make_env(a['kind'], detail=a['detail'], context=a['context'], source=a['source'], raw=a['raw']), error_context='pptx-translate')
            logger.error('%s', payload['log_message'])
            return
        _translate_runtime.finish(task_id, result=payload['task_result'])
        logger.info('%s', payload['log_message'])
    except Exception as e:
        if task['abort_event'].is_set():
            _translate_runtime.finish(task_id)
            logger.info('[PPTX-Translate] Task %s aborted', task_log_tag(task_id))
            return
        from lib.error_envelope import from_exception as _err_from_exc
        _translate_runtime.finish(task_id, error=_err_from_exc(e, context='pptx-translate', source='routes.translate:pptx'), error_context='pptx-translate')
        logger.error('[PPTX-Translate] Task %s failed: %s', task_log_tag(task_id), e, exc_info=True)
    finally:
        try:
            if os.path.isfile(input_path):
                os.remove(input_path)
        except Exception as e:
            logger.debug('[PPTX-Translate] Failed to clean up input: %s', e)
