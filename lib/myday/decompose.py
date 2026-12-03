"""Decompose one owner goal into small suggested items (pure-Rust prompt & parser)."""
from __future__ import annotations

from collections.abc import Callable, Iterable, Mapping
import json

from lib.billing import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
SYSTEM = _rust_bridge.call('myday_decompose_system_prompt')


class DecompositionError(RuntimeError):
    """The model gave no usable proposal list; the goal is unchanged."""


def build_messages(goal: Mapping, workers: Iterable[Mapping] = ()) -> list[dict]:
    """The prompt: the goal, its decided items, declined suggestions and linked Workers."""
    return _rust_bridge.call(
        'myday_decompose_build_messages',
        {'goal': dict(goal), 'workers': [dict(w) for w in workers]},
    )


def parse_items(content: str) -> list[str] | None:
    """Item texts from the model's JSON answer; None when it is not a proposal list."""
    from lib.llm.llm_json import extract_json
    data = extract_json(content or '', repair=True)
    return _rust_bridge.call('myday_decompose_parse_items', {'data': data}, sanitize=True)


def _dispatch(messages: list[dict], owner: int) -> str:
    from lib.key_stats import strict_billing_stop_admission
    from lib.llm_dispatch.api import dispatch_chat
    from lib.production.llm_policy import optional_llm_max_429_attempts
    with strict_billing_stop_admission():
        content, usage = dispatch_chat(
            messages, capability='text', owner_user_id=owner,
            log_prefix='[MyDayGoals]',
            max_429_attempts=optional_llm_max_429_attempts(),
        )
    route = usage.get('_dispatch', {}) if isinstance(usage, dict) else {}
    logger.info('[MyDayGoals] decomposition via %s in %sms', route.get('model', '?'),
                route.get('latency_ms', '?'))
    return content


def propose_items(owner: int, goal: Mapping, *, workers: Iterable[Mapping] = (),
                  llm: Callable[[list[dict], int], str] | None = None) -> list[str]:
    """Ask the model once for the goal's missing items; raise DecompositionError on no usable answer."""
    messages = build_messages(goal, workers)
    try:
        content = (llm or _dispatch)(messages, owner)
    except DecompositionError:
        raise
    except Exception as error:
        raise DecompositionError(f'The model call failed: {error}') from error
    texts = parse_items(content)
    if texts is None:
        logger.warning('[MyDayGoals] unusable decomposition answer: %.300s', json.dumps(content)[:300])
        raise DecompositionError('The model did not return an item list')
    return texts


__all__ = ['DecompositionError', 'SYSTEM', 'build_messages', 'parse_items', 'propose_items']
