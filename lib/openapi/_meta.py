"""lib/openapi/_meta.py — the ``@api_meta`` decorator (Rust-validated)."""

from __future__ import annotations

import asyncio
import functools
from typing import Any, Optional

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def api_meta(*, summary: str = '', description: str = '',
             tags: Optional[list[str]] = None,
             scope: str = '',
             request_body: Optional[dict] | bool = None,
             responses: Optional[dict] = None,
             parameters: Optional[list[dict]] = None,
             extensions: Optional[dict] = None,
             deprecated: bool = False,
             public: bool = False) -> Any:
    """Attach validated OpenAPI metadata to a route handler."""
    if extensions is not None and any(not isinstance(k, str) for k in extensions):
        raise ValueError('OpenAPI extension keys must start with x-')
    meta = _tail_call('openapi.build_meta', {
        'summary': summary,
        'description': description,
        'tags': list(tags or []),
        'scope': scope,
        'request_body': request_body,
        'responses': responses,
        'parameters': list(parameters or []),
        'extensions': dict(extensions or {}),
        'deprecated': bool(deprecated),
        'public': bool(public),
    })

    def decorator(fn):
        fn._api_meta = meta
        if asyncio.iscoroutinefunction(fn):
            @functools.wraps(fn)
            async def wrapper(*args, **kwargs):
                return await fn(*args, **kwargs)
        else:
            @functools.wraps(fn)
            def wrapper(*args, **kwargs):
                return fn(*args, **kwargs)
        wrapper._api_meta = meta
        return wrapper

    return decorator
