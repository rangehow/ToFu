"""Typed public values for the embeddable and headless Tofu runtime (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field
import json
import os
from typing import Any, Mapping

from lib.billing import _rust_bridge

CUSTOM_TOOLS_MODES = frozenset({'augment', 'exclusive'})


class AgentRuntimeError(RuntimeError):
    """Base class for public runtime failures."""


class AgentConfigurationError(AgentRuntimeError, ValueError):
    """The runtime or request is missing required configuration."""


class AgentOverloadedError(AgentRuntimeError):
    """The local runtime reached its configured in-flight limit."""


class AgentTimeoutError(AgentRuntimeError, TimeoutError):
    """A run did not become terminal within the caller's deadline."""


class AgentClosedError(AgentRuntimeError):
    """A new run was submitted after :meth:`AgentRuntime.close`."""


def _env_first(environ: Mapping[str, str], *names: str) -> str:
    for name in names:
        if value := str(environ.get(name) or '').strip():
            return value
    return ''


@dataclass(frozen=True, slots=True)
class ModelRoutingConfig:
    document: Mapping[str, Any]
    model: Mapping[str, str]
    routing: Mapping[str, Any] = field(default_factory=dict)
    credential_secrets: Mapping[str, str] = field(default_factory=dict, repr=False)

    def __post_init__(self) -> None:
        from lib.model_routing import ModelRoutingError, normalize_document, parse_native_model_selection
        try:
            document, model, routing = normalize_document(self.document), dict(self.model), dict(self.routing or {})
            parse_native_model_selection({'model': model, 'routing': routing})
        except (ModelRoutingError, TypeError, ValueError) as exc:
            raise AgentConfigurationError(str(exc)) from exc
        if not isinstance(self.credential_secrets, Mapping):
            raise AgentConfigurationError('credential_secrets must be an object keyed by secret_reference')
        secrets = _rust_bridge.call('agent_validate_secrets', {'document': document, 'credential_secrets': {str(k or ''): ('' if v is None else str(v)) for k, v in self.credential_secrets.items()}}, strict=True)
        for attr, val in (('document', document), ('model', model), ('routing', routing), ('credential_secrets', secrets)):
            object.__setattr__(self, attr, val)

    @classmethod
    def from_mapping(cls, value: Mapping[str, Any]) -> 'ModelRoutingConfig':
        if not isinstance(value, Mapping):
            raise AgentConfigurationError('model_routing must be an object')
        env = _rust_bridge.call('agent_extract_routing_envelope', {'value': dict(value)}, sanitize=True)
        return cls(document=env['document'], model=env['model'], routing=env['routing'], credential_secrets=env['credential_secrets'])

    @classmethod
    def from_env(cls, environ: Mapping[str, str] | None = None, *, required: bool = False) -> 'ModelRoutingConfig | None':
        raw = _env_first(os.environ if environ is None else environ, 'TOFU_AGENT_MODEL_ROUTING')
        if not raw:
            if required:
                raise AgentConfigurationError('TOFU_AGENT_MODEL_ROUTING is required')
            return None
        try:
            decoded = json.loads(raw)
        except json.JSONDecodeError as exc:
            raise AgentConfigurationError('TOFU_AGENT_MODEL_ROUTING must be valid JSON') from exc
        if not isinstance(decoded, Mapping):
            raise AgentConfigurationError('TOFU_AGENT_MODEL_ROUTING must be a JSON object')
        return cls.from_mapping(decoded)

    @property
    def model_id(self) -> str:
        return str(self.model.get('model_id') or self.model.get('offering_id') or '')

    def public_dict(self) -> dict[str, Any]:
        from lib.model_routing import public_projection
        return _rust_bridge.call('agent_model_routing_public_dict', {'public_projection': public_projection(self.document), 'model': dict(self.model), 'routing': dict(self.routing), 'credential_secrets': dict(self.credential_secrets)}, strict=True)


@dataclass(slots=True)
class AgentRequest:
    messages: list[dict]
    model: Mapping[str, str] | None = None
    routing: dict = field(default_factory=dict)
    model_routing: ModelRoutingConfig | Mapping[str, Any] | None = None
    config: dict = field(default_factory=dict)
    capabilities: dict = field(default_factory=dict)
    custom_tools: list[dict] = field(default_factory=list)
    custom_tools_mode: str = 'augment'
    trajectory: str | None = None
    conversation_id: str = ''
    request_id: str = ''
    timeout_s: float | None = 600.0

    def __post_init__(self) -> None:
        if self.timeout_s is not None and not isinstance(self.timeout_s, (int, float, str)):
            raise AgentConfigurationError('timeout_s must be numeric')
        if isinstance(self.timeout_s, float) and self.timeout_s != self.timeout_s:
            raise AgentConfigurationError('timeout_s must be positive')
        v = _rust_bridge.call('agent_validate_request', {
            'messages': ([{'role': m.get('role')} if isinstance(m, dict) else 0 for m in self.messages] if isinstance(self.messages, list) else 0),
            'model': None if self.model is None else ({} if isinstance(self.model, Mapping) else 0),
            'routing': {} if isinstance(self.routing, Mapping) else 0,
            'config': {} if isinstance(self.config, Mapping) else 0,
            'capabilities': {} if isinstance(self.capabilities, Mapping) else 0,
            'custom_tools': ([{} if isinstance(t, Mapping) else 0 for t in self.custom_tools] if isinstance(self.custom_tools, list) else 0),
            'custom_tools_mode': str(self.custom_tools_mode or ''),
            'trajectory': self.trajectory if self.trajectory is None else str(self.trajectory),
            'conversation_id': str(self.conversation_id or ''), 'request_id': str(self.request_id or ''),
            'timeout_s': self.timeout_s,
        }, sanitize=True)
        self.model = dict(self.model) if self.model is not None else None
        self.routing, self.config, self.capabilities, self.custom_tools = dict(self.routing), dict(self.config), dict(self.capabilities), list(self.custom_tools)
        self.custom_tools_mode, self.trajectory, self.conversation_id, self.request_id, self.timeout_s = v['custom_tools_mode'], v['trajectory'], v['conversation_id'], v['request_id'], v['timeout_s']
        from lib.agent_core.run_contract import ToolSelectionError, resolve_tool_selection
        for source in (self.config, self.capabilities):
            if (sel := source.get('tools')) is not None and not isinstance(sel, Mapping):
                try:
                    resolve_tool_selection(sel)
                except ToolSelectionError as exc:
                    raise AgentConfigurationError(str(exc)) from exc
        if self.model_routing is not None and not isinstance(self.model_routing, (ModelRoutingConfig, Mapping)):
            raise AgentConfigurationError('model_routing must be an object')
        if self.model_routing is not None and not isinstance(self.model_routing, ModelRoutingConfig):
            env = dict(self.model_routing)
            if self.model is not None:
                env['model'] = self.model
            if self.routing:
                env['routing'] = self.routing
            self.model_routing = ModelRoutingConfig.from_mapping(env)


@dataclass(frozen=True, slots=True)
class AgentResult:
    id: str
    task_id: str
    model: str
    status: str
    finish_reason: str
    content: str
    thinking: str
    usage: Mapping[str, Any]
    n_tool_rounds: int
    error: Mapping[str, Any] | None = None
    tool_calls: tuple[Mapping[str, Any], ...] = ()
    provider_id: str = ''
    trajectory_format: str = ''
    trajectory: Any = None
    raw: Mapping[str, Any] = field(default_factory=dict, repr=False)

    @classmethod
    def from_payload(cls, payload: Mapping[str, Any]) -> 'AgentResult':
        keys = ('id', 'task_id', 'model', 'status', 'finish_reason', 'content', 'thinking', 'usage', 'n_tool_rounds', 'error', 'provider_id', 'trajectory_format')
        p = _rust_bridge.call('agent_project_result_payload', {'payload': {k: payload.get(k) for k in keys}}, sanitize=True)
        return cls(p['id'], p['task_id'], p['model'], p['status'], p['finish_reason'], p['content'], p['thinking'], dict(payload.get('usage') or {}), p['n_tool_rounds'], p['error'], tuple(payload.get('tool_calls') or ()), p['provider_id'], p['trajectory_format'], payload.get('trajectory'), dict(payload))

    @property
    def ok(self) -> bool:
        from lib.turn_verdict import TurnStatus, derive_task_verdict
        if _rust_bridge.call('agent_result_is_handoff', {'finish_reason': self.finish_reason}, strict=True):
            return False
        evidence = {**self.raw, 'status': self.status, 'finishReason': self.finish_reason, 'finish_reason': self.finish_reason, 'error': self.error}
        return self.status == 'done' and derive_task_verdict(evidence).status is TurnStatus.COMPLETED

    def to_dict(self) -> dict[str, Any]:
        return dict(self.raw)


__all__ = ['AgentClosedError', 'AgentConfigurationError', 'AgentOverloadedError', 'AgentRequest', 'AgentResult', 'AgentRuntimeError', 'AgentTimeoutError', 'CUSTOM_TOOLS_MODES', 'ModelRoutingConfig']
