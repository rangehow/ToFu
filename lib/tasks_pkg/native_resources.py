"""Compile native byte bounds from issued launch and transport policies.

Entry compile_native_resources. Consumes the existing launch_policy result and
owned native host Budget; never probes hardware, allocates workers, or selects
HTTP, model, recovery or persistence policy. Explicit overrides remain visible.
"""
from collections.abc import Mapping
import math

from lib.agent_core.native_process import Budget
from lib.tasks_pkg import _core_rust_bridge as _core_bridge


def compile_native_transport_budget(*, launch_policy, shutdown_seconds):
    """Size the existing image/stdio owner without probing or allocating work."""
    from lib.agent_core.native_artifact import SPEC
    if (not isinstance(launch_policy, Mapping)
            or type(launch_policy.get('frame_maximum')) is not int
            or launch_policy['frame_maximum'] <= 0):
        raise ValueError('native transport requires issued launch capacity')
    frame_bytes = launch_policy['frame_maximum']
    return Budget(max_inflight=1, binary_bytes=SPEC['maximum_unpacked_bytes'],
                  configuration_bytes=frame_bytes, frame_bytes=frame_bytes,
                  shutdown_seconds=shutdown_seconds)


_RESOURCE_KEYS = (
    'event_bytes', 'output_bytes', 'request_bytes', 'retained_bytes',
    'feedback_bytes', 'tool_frame_bytes', 'tool_calls',
    'round_preparation_bytes', 'rounds', 'deadline_ms', 'total_tool_calls',
)


def compile_native_resources(configuration, *, transport: Budget, launch_policy):
    if (not isinstance(configuration, Mapping) or not isinstance(transport, Budget)
            or not isinstance(launch_policy, Mapping)):
        cfg_payload = None
        cap_payload = None
        cfg_bytes = 0
        frm_bytes = 0
    else:
        cfg_payload = {
            k: ('__nonfinite__' if type(configuration[k]) is float and not math.isfinite(configuration[k]) else configuration[k])
            for k in _RESOURCE_KEYS if k in configuration
        }
        cap_payload = launch_policy.get('frame_maximum')
        if type(cap_payload) is float and not math.isfinite(cap_payload):
            cap_payload = '__nonfinite__'
        cfg_bytes = transport.configuration_bytes
        frm_bytes = transport.frame_bytes
    validated = _core_bridge.call(
        'runtime_and_workspace.compile_native_resources',
        {
            'configuration': cfg_payload,
            'capacity': cap_payload,
            'configuration_bytes': cfg_bytes,
            'frame_bytes': frm_bytes,
        },
        sanitize=True,
    )
    return {**configuration, **validated}
