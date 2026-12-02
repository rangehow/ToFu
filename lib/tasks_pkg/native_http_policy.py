"""Compile production native HTTP policy from the existing transport owner.

Entry compile_native_http_policy is explicit trusted application composition.
It reads the LLM owner's cached launch-scaled keepalive and timeout settings;
it creates no probe, client, task, pool or production backend selection.
"""
from collections.abc import Mapping
import math

from lib.tasks_pkg import _core_rust_bridge as _core_bridge


def _json_scalar(value, *, positive_inf_sentinel: bool = False):
    if value is None or type(value) in (bool, int, str):
        return value
    if type(value) is float:
        if math.isfinite(value):
            return value
        if positive_inf_sentinel and value > 0:
            return 1e300
        return {'__invalid__': True}
    return {'__invalid__': True}


def compile_native_http_policy(overrides=None):
    """Return a detached policy; explicit overrides never alter the owner."""
    if overrides is None:
        encoded_overrides = None
    elif isinstance(overrides, Mapping):
        encoded_overrides = {str(k): _json_scalar(v) for k, v in overrides.items()}
    else:
        encoded_overrides = '__not_mapping__'

    from lib.llm import _transport as owner

    idle_seconds = owner.stream_idle_timeout_seconds()
    defaults = {
        'max_keepalive_connections': _json_scalar(owner.LLM_MAX_KEEPALIVE_CONNECTIONS),
        'keepalive_expiry_s': _json_scalar(owner.LLM_KEEPALIVE_EXPIRY_S),
        'connect_timeout': _json_scalar(owner.CONNECT_TIMEOUT),
        'write_timeout': _json_scalar(owner.WRITE_TIMEOUT),
        'stream_idle_s': _json_scalar(idle_seconds, positive_inf_sentinel=True),
        'drain_timeout_s': _json_scalar(owner.POST_TERMINAL_DRAIN_TIMEOUT_S),
        'drain_bytes': _json_scalar(owner.POST_TERMINAL_DRAIN_MAX_BYTES),
        'drain_chunks': _json_scalar(owner.POST_TERMINAL_DRAIN_MAX_CHUNKS),
    }
    return _core_bridge.call(
        'runtime_and_workspace.compile_native_http_policy',
        {'defaults': defaults, 'overrides': encoded_overrides},
    )
