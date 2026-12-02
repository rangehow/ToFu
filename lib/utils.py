"""lib/utils.py — Shared utility functions used across lib/ and routes/ (pure-Rust backed)."""

import ast
import copy
import hashlib
import json
import sys

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

__all__ = ['safe_json', 'safe_float', 'repair_json', 'fast_deepcopy',
           'fast_deepcopy_with_retained_bytes', 'retained_graph_bytes',
           'HASHLIB_GIL_RELEASE_BYTES', 'sha256_holding_gil', 'update_holding_gil']

logger = get_logger(__name__)

_DEEPCOPY_ATOMIC_TYPES = frozenset({type(None), bool, int, float, complex, str, bytes})
_DETACHED_GRAPH_OVERHEAD_BYTES = 1024


def fast_deepcopy(value):
    return _fast_deepcopy(value, {})


def _keep_alive_during_copy(value, memo):
    try:
        memo[id(memo)].append(value)
    except KeyError:
        memo[id(memo)] = [value]


def _fast_deepcopy(value, memo):
    kind = type(value)
    if kind in _DEEPCOPY_ATOMIC_TYPES:
        return value
    if kind is dict:
        copied = memo.get(id(value))
        if copied is not None:
            return copied
        result = {}
        memo[id(value)] = result
        _keep_alive_during_copy(value, memo)
        for key, child in value.items():
            if type(key) not in _DEEPCOPY_ATOMIC_TYPES:
                key = _fast_deepcopy(key, memo)
            result[key] = (child if type(child) in _DEEPCOPY_ATOMIC_TYPES
                           else _fast_deepcopy(child, memo))
        return result
    if kind is list:
        copied = memo.get(id(value))
        if copied is not None:
            return copied
        result = []
        memo[id(value)] = result
        _keep_alive_during_copy(value, memo)
        append = result.append
        for child in value:
            append(child if type(child) in _DEEPCOPY_ATOMIC_TYPES
                   else _fast_deepcopy(child, memo))
        return result
    return copy.deepcopy(value, memo)


def retained_graph_bytes(*values) -> int:
    pending = list(values)
    seen = set()
    total = _DETACHED_GRAPH_OVERHEAD_BYTES
    while pending:
        value = pending.pop()
        identity = id(value)
        if identity in seen:
            continue
        seen.add(identity)
        total += sys.getsizeof(value)
        if isinstance(value, dict):
            pending.extend(value.keys())
            pending.extend(value.values())
        elif isinstance(value, (list, tuple)):
            pending.extend(value)
    return total


class _MeasuredGraphCopy:

    def __init__(self):
        self.memo = {}
        self.seen = set()
        self.retained_bytes = _DETACHED_GRAPH_OVERHEAD_BYTES
        self.used_fallback = False

    def copy(self, value):
        kind = type(value)
        identity = id(value)
        seen = self.seen
        if kind in _DEEPCOPY_ATOMIC_TYPES:
            if identity not in seen:
                seen.add(identity)
                self.retained_bytes += sys.getsizeof(value)
            return value
        memo = self.memo
        if identity in memo:
            return memo[identity]
        getsize = sys.getsizeof
        charge = 0
        if kind is dict:
            result = {}
            memo[identity] = result
            _keep_alive_during_copy(value, memo)
            seen.add(id(result))
            for key, child in value.items():
                if type(key) not in _DEEPCOPY_ATOMIC_TYPES:
                    key = self.copy(key)
                elif id(key) not in seen:
                    seen.add(id(key))
                    charge += getsize(key)
                if type(child) not in _DEEPCOPY_ATOMIC_TYPES:
                    child = self.copy(child)
                elif id(child) not in seen:
                    seen.add(id(child))
                    charge += getsize(child)
                result[key] = child
            self.retained_bytes += charge + getsize(result)
            return result
        if kind is list:
            result = []
            memo[identity] = result
            _keep_alive_during_copy(value, memo)
            seen.add(id(result))
            append = result.append
            for child in value:
                if type(child) not in _DEEPCOPY_ATOMIC_TYPES:
                    child = self.copy(child)
                elif id(child) not in seen:
                    seen.add(id(child))
                    charge += getsize(child)
                append(child)
            self.retained_bytes += charge + getsize(result)
            return result
        self.used_fallback = True
        return copy.deepcopy(value, memo)


def fast_deepcopy_with_retained_bytes(value):
    owner = _MeasuredGraphCopy()
    result = owner.copy(value)
    retained = (retained_graph_bytes(result) if owner.used_fallback
                else owner.retained_bytes)
    return result, retained


def safe_json(raw, default=None, label=''):
    if not raw:
        return default
    try:
        return json.loads(raw)
    except (json.JSONDecodeError, TypeError) as exc:
        logger.warning('corrupt JSON in DB column %s: %s', label, exc, exc_info=True)
        return default


def _bracket_match_fix(s: str) -> str:
    return str(_rust_call('utils.bracket_match_fix', {'text': str(s)}))


def repair_json(raw: str) -> dict:
    """Best-effort repair of common LLM JSON malformations (pure-Rust engine)."""
    res = _rust_call('utils.repair_json', {'raw': str(raw)})
    if res.get('ok'):
        return res['value']
    candidate = str(res.get('candidate') or '')
    try:
        val = ast.literal_eval(candidate)
        if isinstance(val, dict):
            return val
    except (ValueError, SyntaxError):
        logger.debug('repair_json: python-literal fallback failed')
    return json.loads(candidate, strict=False)


_repair_json = repair_json


def safe_float(v, default=0.0):
    try:
        return _rust_call('utils.safe_float', {
            'value': v, 'default': default,
        }, sanitize=True, strict=False)
    except (ValueError, TypeError):
        return default


HASHLIB_GIL_RELEASE_BYTES = 2048
_GIL_HELD_SLICE_BYTES = HASHLIB_GIL_RELEASE_BYTES - 1


def update_holding_gil(hasher, data: bytes) -> None:
    size = len(data)
    if size < HASHLIB_GIL_RELEASE_BYTES:
        hasher.update(data)
        return
    view = memoryview(data)
    for start in range(0, size, _GIL_HELD_SLICE_BYTES):
        hasher.update(view[start:start + _GIL_HELD_SLICE_BYTES])


def sha256_holding_gil(data: bytes = b''):
    hasher = hashlib.sha256()
    update_holding_gil(hasher, data)
    return hasher


def md5_holding_gil(data: bytes = b''):
    hasher = hashlib.md5()
    update_holding_gil(hasher, data)
    return hasher
