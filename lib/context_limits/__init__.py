"""Auto-learned per-(provider, model) context-window limits (pure-Rust backed)."""

import threading

from lib.log import get_logger

logger = get_logger(__name__)

from lib.context_limits._store import (  # noqa: E402,F401
    _MAX_LEARNABLE, _MIN_LEARNABLE, _key, _load, _persist,
)

_lock = threading.Lock()
_LEARNED: dict[str, int] = {}
_META: dict[str, dict] = {}
_LEARNED, _META = _load()

from lib.context_limits._lookup import (  # noqa: E402,F401
    _SHRINK_TTL_DAYS, _SHRINK_TTL_SEC,
    lookup_learned_context_limit, resolve_learned_context_limit,
)
from lib.context_limits._learn import (  # noqa: E402,F401
    _BIG_DROP_FACTOR, _EXPAND_HEADROOM, _MIN_SHRINK_FACTOR,
    _REQUIRED_STRIKES, _STRIKE_WINDOW_SEC,
    _clear_pending_strikes, _register_strike,
    learn_expand_from_success, learn_shrink_from_error,
)

__all__ = [
    'lookup_learned_context_limit', 'resolve_learned_context_limit',
    'learn_shrink_from_error', 'learn_expand_from_success',
]
