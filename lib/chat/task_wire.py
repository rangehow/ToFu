"""Serialization and recovery helpers for the generic task transport."""

from __future__ import annotations

import json
import orjson

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _dumps_yielding(obj) -> str:
    try:
        return orjson.dumps(obj).decode('utf-8')
    except (TypeError, ValueError) as e:
        logger.warning('[Chat] orjson snapshot encode failed (%s); falling back to stdlib iterencode', e)
        return ''.join(json.JSONEncoder(ensure_ascii=False).iterencode(obj))


def _running_checkpoint_verdict(sharded: bool):
    res = _tail_call('chat.running_checkpoint_verdict', {'sharded': bool(sharded)})
    return (str(res[0]), bool(res[1]))


def _loads_yielding(raw):
    try:
        return orjson.loads(raw)
    except (TypeError, ValueError) as e:
        logger.warning('[Chat] orjson snapshot parse failed (%s); falling back to stdlib json.loads', e)
        return json.loads(raw)


def _warm_resume_serviceable(resume_cursor, base_cursor, next_cursor):
    from lib.task_replay.task_replay import sse_resume_serviceable
    return sse_resume_serviceable(resume_cursor, base_cursor=base_cursor, next_cursor=next_cursor)


__all__ = [
    '_dumps_yielding', '_loads_yielding',
    '_running_checkpoint_verdict', '_warm_resume_serviceable',
]
