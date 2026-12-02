"""lib/openapi/_paths.py — Flask-rule ↔ OpenAPI-path helpers (Rust-backed)."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_FLASK_VAR_RE = re.compile(r'<(?:[^:>]+:)?([^>]+)>')
_SKIP_PATTERNS = (
    re.compile(r'^/static(/|$)'),
    re.compile(r'^/$'),
    re.compile(r'^/(trading\.html|index\.html|favicon\.ico)$'),
    re.compile(r'^/api/openapi\.'),
    re.compile(r'^/api/docs(/|$)'),
    re.compile(r'^/api/redoc(/|$)'),
)


def _flask_to_openapi_path(rule: str) -> str:
    return _tail_call('openapi.flask_to_openapi_path', {'rule': rule})


def _path_parameters(rule: str) -> list[dict]:
    return _tail_call('openapi.path_parameters', {'rule': rule})


def _skip_rule(path: str) -> bool:
    return _tail_call('openapi.skip_rule', {'path': path})


def _auto_tags(path: str) -> list[str]:
    return _tail_call('openapi.auto_tags', {'path': path})


def _default_description() -> str:
    return _tail_call('openapi.default_description')
