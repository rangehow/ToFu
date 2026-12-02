"""Public management schemas resolved against the canonical definition authority (Rust-backed)."""

from functools import lru_cache
import json

from lib.billing import _rust_bridge
from .conditions import check_json_bounds
from .contract import LIMITS
from .errors import AutomationError


@lru_cache(maxsize=1)
def _resolved_json() -> str:
    return json.dumps(_rust_bridge.call('auto_management_schema'), ensure_ascii=False)


def schema():
    return json.loads(_resolved_json())


def fragment(name):
    from lib.openapi import schema_definition
    return schema_definition(schema(), name)


def limits():
    return schema()['x-limits']


def validate(name, value):
    if name.endswith('Request'):
        check_json_bounds(value, max_depth=LIMITS['jsonDepth'] + 1, max_nodes=LIMITS['jsonNodes'] + 16)
    try:
        _rust_bridge.call('auto_validate_management', {'name': name, 'value': value}, strict=True)
    except AutomationError:
        raise
    except (TypeError, ValueError) as exc:
        raise AutomationError('invalid_management_request', 'Invalid automation ' + name) from exc
