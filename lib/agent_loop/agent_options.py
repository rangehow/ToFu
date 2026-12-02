"""lib/agent_loop/agent_options.py — Typed configuration object for an agent run (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field, fields
import math
from typing import Any, Optional

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def _pack(value: Any, stash: list[Any]) -> Any:
    if value is None or isinstance(value, (bool, int, str)):
        return value
    if isinstance(value, float):
        if math.isfinite(value):
            return value
    elif isinstance(value, list):
        return [_pack(item, stash) for item in value]
    elif isinstance(value, dict) and '__tofu_opaque__' not in value and all(isinstance(k, str) for k in value):
        return {k: _pack(v, stash) for k, v in value.items()}
    idx = len(stash)
    stash.append(value)
    return {'__tofu_opaque__': idx, 'truthy': bool(value), 'repr': str(value)}


def _unpack(value: Any, stash: list[Any]) -> Any:
    if isinstance(value, dict):
        if '__tofu_opaque__' in value:
            return stash[int(value['__tofu_opaque__'])]
        return {k: _unpack(v, stash) for k, v in value.items()}
    if isinstance(value, list):
        return [_unpack(item, stash) for item in value]
    return value


@dataclass
class TofuOptions:
    """Typed agent-run options (snake_case Python ↔ camelCase wire format)."""

    model: str = ''
    preset: str = ''
    max_tokens: int = 128000
    temperature: float = 1.0
    thinking_enabled: Optional[bool] = None
    thinking_depth: str = ''
    default_thinking_depth: str = 'medium'

    search_mode: str = 'multi'
    fetch_enabled: bool = True
    code_exec_enabled: bool = False
    memory_enabled: bool = True
    browser_enabled: bool = False
    desktop_enabled: bool = False
    image_gen_enabled: bool = False
    human_guidance_enabled: bool = False
    scheduler_enabled: bool = False
    mcp_enabled: bool = True

    project_path: str = ''
    project_paths: Optional[list] = None
    read_only_paths: Optional[list] = None

    tools: Optional[list] = None
    messages: Optional[list] = None
    tool_history: Optional[list] = None

    profile: str = ''
    autopilot: bool = False
    disable_model_fallback: bool = False

    auto_apply: bool = True
    content_prefix: str = ''
    browser_client_id: str = ''
    exclude_last: bool = False
    user_id: str = ''

    checkpoint_tool_rounds: Optional[list] = None
    checkpoint_usage: bool = False
    checkpoint_api_rounds: bool = False
    checkpoint_modified_files: bool = False
    checkpoint_modified_file_list: bool = False
    checkpoint_modified_files_truncated: bool = False

    extras: dict = field(default_factory=dict)

    @classmethod
    def from_cfg(cls, cfg: Optional[dict]) -> 'TofuOptions':
        if not cfg:
            return cls()
        if not isinstance(cfg, dict):
            logger.warning('[TofuOptions] from_cfg: expected dict, got %s — ignored', type(cfg).__name__)
            return cls()
        stash: list[Any] = []
        packed = {str(k): _pack(v, stash) for k, v in cfg.items()}
        res = _tail_call('agent_loop.options_from_cfg', {'cfg': packed})
        kwargs = _unpack(res['attrs'], stash)
        extras = _unpack(res['extras'], stash)
        if extras:
            logger.debug('[TofuOptions] %d unknown cfg key(s): %s',
                         len(extras), ', '.join(res['unknown_keys'])[:200])
            kwargs['extras'] = extras
        try:
            return cls(**kwargs)
        except TypeError as e:
            logger.warning('[TofuOptions] from_cfg dataclass init failed: %s — falling back to empty options + full extras', e)
            return cls(extras=dict(cfg))

    def to_cfg(self) -> dict:
        stash: list[Any] = []
        attrs = {f.name: _pack(getattr(self, f.name), stash) for f in fields(self) if f.name != 'extras'}
        extras = {str(k): _pack(v, stash) for k, v in self.extras.items()}
        res = _tail_call('agent_loop.options_to_cfg', {'attrs': attrs, 'extras': extras})
        return _unpack(res, stash)

    @classmethod
    def openapi_schema(cls) -> dict:
        return _tail_call('agent_loop.options_openapi_schema', {})

    def replace(self, **kwargs) -> 'TofuOptions':
        existing = {f.name: getattr(self, f.name) for f in fields(self)}
        existing.update(kwargs)
        return type(self)(**existing)


__all__ = ['TofuOptions']
