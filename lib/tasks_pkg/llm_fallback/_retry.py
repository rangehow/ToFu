"""Fallback-model resolution and empty-stop retry flagging (Rust-backed)."""

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_DEFAULT_FALLBACK_MAX_429_ATTEMPTS = 3
_HARD_MAX_FALLBACK_429_ATTEMPTS = 16


def _fallback_max_429_attempts(task: dict | None = None) -> int:
    raw_value = None
    if isinstance(task, dict):
        config = task.get('config')
        if isinstance(config, dict):
            raw_value = config.get('fallbackMax429Attempts')
    return int(
        _rust_bridge.call(
            'llm_fallback.fallback_max_429_attempts',
            {'raw_value': raw_value},
            sanitize=True,
        )
    )


def _get_fallback_model(task: dict | None = None) -> str:
    if task is not None:
        try:
            if (task.get('config') or {}).get('disableModelFallback'):
                return ''
        except Exception as e:
            logger.debug('disableModelFallback check failed: %s', e)
    import lib as _lib
    return getattr(_lib, 'FALLBACK_MODEL', '') or ''


def _get_pool_rescue_model(failed_models=None) -> str:
    import lib as _lib
    candidate = str(getattr(_lib, 'LLM_MODEL', '') or '')
    return str(
        _rust_bridge.call(
            'llm_fallback.get_pool_rescue_model',
            {'llm_model': candidate, 'failed_models': list(failed_models or ())},
            sanitize=True,
        )
    )


def _flag_empty_stop_for_retry(
    assistant_msg: dict,
    finish_reason,
    task: dict,
    round_num: int,
    usage: dict,
) -> bool:
    should_flag = bool(
        _rust_bridge.call(
            'llm_fallback.should_flag_empty_stop_for_retry',
            {
                'assistant_msg': assistant_msg,
                'finish_reason': finish_reason if isinstance(finish_reason, str) else None,
                'task_aborted': bool(task.get('aborted')),
                'task_has_error': bool(task.get('error')),
                'usage_has_stream_anomaly': bool(usage.get('_stream_anomaly')),
            },
            sanitize=True,
        )
    )
    if not should_flag:
        return False
    usage['_empty_stop'] = True
    usage['_stream_anomaly'] = True
    return True
