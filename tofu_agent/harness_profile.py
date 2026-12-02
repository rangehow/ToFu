"""Explicit standalone harness policy; never a second tool parser/executor (Rust-backed)."""

from __future__ import annotations

from lib.billing import _rust_bridge
from lib.llm.terminal_tool_text import classify_longcat_tool_text as classify_longcat_tool_text
from tofu_agent.models import AgentConfigurationError

HARNESS_PROFILES = ('auto', 'off', 'longcat_flash')


def validate_harness_profile(value: str) -> str:
    if not isinstance(value, str):
        raise AgentConfigurationError('harnessProfile must be auto, off or longcat_flash')
    return _rust_bridge.call('agent_validate_harness_profile', {'value': value}, strict=True)


def apply_harness_profile(config: dict, default: str = 'auto') -> dict:
    """Default native exposure without overriding caller policy or authority."""
    if not isinstance(config, dict):
        raise AgentConfigurationError('config must be an object')
    # Preserve opaque non-JSON values in config by applying policy on the profile/tools keys
    # via Rust and merging the updated keys onto a shallow/tools copy.
    profile_val = config.get('harnessProfile', default)
    if not isinstance(profile_val, str):
        raise AgentConfigurationError('harnessProfile must be auto, off or longcat_flash')
    subset: dict = {'harnessProfile': profile_val}
    if 'tools.nativeExposure' in config:
        subset['tools.nativeExposure'] = config['tools.nativeExposure']
    if isinstance(config.get('tools'), dict):
        subset['tools'] = {
            k: v for k, v in config['tools'].items()
            if k in ('nativeExposure', 'toolSearch', 'programmaticCalling')
        }
    patched = _rust_bridge.call(
        'agent_apply_harness_profile',
        {'config': subset, 'default': default},
        strict=True,
    )
    from copy import deepcopy
    result = deepcopy(config)
    if profile_val == 'off':
        return result
    result['harnessProfile'] = patched['harnessProfile']
    for k in ('tools.nativeExposure', 'tools.toolSearch', 'tools.programmaticCalling'):
        if k in patched:
            result[k] = patched[k]
    if isinstance(result.get('tools'), dict) and isinstance(patched.get('tools'), dict):
        result['tools'].update(patched['tools'])
    return result
