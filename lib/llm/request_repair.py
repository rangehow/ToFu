"""lib/llm/request_repair.py — Evidence-driven request repair (Rust-backed)."""

from __future__ import annotations

import json
import os
import threading
import time
import uuid

from lib.llm._rust_bridge import call as _rust_call
from lib.llm.llm_errors import (
    REPAIRABLE_PARAMETER_WIRE_NAMES,
    REQUEST_REPAIR_ERRORS,
    MissingRequestHeaderError,
    ModelLimitError,
    ThinkingBlockBindingError,
    UnsupportedRequestParameterError,
    _PROVIDER_REFUSAL_ATTR,
    _safe_generated_header_name,
    mark_provider_refusal,
)
from lib.log import get_logger

logger = get_logger(__name__)

THINKING_DISPLAY = 'thinking.display'
REPAIRABLE_REQUEST_PARAMETERS = frozenset(REPAIRABLE_PARAMETER_WIRE_NAMES.values())
_PARAMETER_BODY_KEYS = {
    'temperature': ('temperature',),
    'top_p': ('top_p',),
    'top_k': ('top_k',),
    'presence_penalty': ('presence_penalty',),
    'frequency_penalty': ('frequency_penalty',),
    'stop': ('stop', 'stop_sequences'),
    'seed': ('seed',),
    'parallel_tool_calls': ('parallel_tool_calls',),
    'logprobs': ('logprobs', 'top_logprobs'),
    'reasoning_effort': ('reasoning_effort', 'effort'),
}

ROUTE_OMISSIONS_CONFIG_KEY = 'route_request_omissions'
OMISSION_TTL_S = 7 * 24 * 3600
MAX_OMISSION_ROUTES = 2_048
REQUEST_HEADERS_KEY = '_required_request_headers'
ROUTE_HEADERS_CONFIG_KEY = 'route_request_headers'
HEADER_TTL_S = 7 * 24 * 3600
MAX_HEADER_ROUTES = 2_048
_MAX_HEADERS_PER_ROUTE = 8
WITHDRAWN_THINKING_TTL_S = 7 * 24 * 3600
MAX_WITHDRAWN_CONVERSATIONS = 1_024
MAX_WITHDRAWN_DIGESTS_PER_CONVERSATION = 512


class RequestRepairState:
    """Per-request ledger bounding same-slot repairs."""

    __slots__ = ('omitted_parameters', 'required_headers',
                 'thinking_withdrawn', 'route_key', 'conversation_key')

    def __init__(self):
        self.omitted_parameters: set[str] = set()
        self.required_headers: dict[str, str] = {}
        self.thinking_withdrawn = False
        self.route_key = ''
        self.conversation_key = ''

    @property
    def repairs(self) -> int:
        return (len(self.omitted_parameters) + len(self.required_headers)
                + int(self.thinking_withdrawn))


def mark_status_line_refusal(error):
    """Witness a non-200 rejection that consumed no provider tokens."""
    mark_provider_refusal(error)
    if isinstance(error, (ModelLimitError, *REQUEST_REPAIR_ERRORS)):
        setattr(error, _PROVIDER_REFUSAL_ATTR, True)
    return error


def _valid_route_key(route_key) -> bool:
    if not isinstance(route_key, str):
        return False
    return bool(_rust_call("repair_valid_route_key", {"route_key": route_key}))


def request_fact_route_key(body, *, provider_id: str = '') -> str:
    """Deployment-precise route identity; provider + wire model as fallback."""
    subset = {}
    for key in ('_route_output_limit_key', 'model', '_admission_provider_id'):
        if key in body:
            subset[key] = body[key]
    return _rust_call("repair_route_key", {"body": subset, "provider_id": str(provider_id or "")})


def conversation_key(body) -> str:
    """Conversation identity (``_conv_id``, else ``_task_id``) or ''."""
    subset = {}
    for key in ('_conv_id', '_task_id'):
        if key in body:
            subset[key] = body[key]
    return _rust_call("repair_conversation_key", {"body": subset})


def _valid_error_code(code) -> str:
    return _rust_call("repair_valid_error_code", {"code": code if isinstance(code, str) else None})


def _sanitize_route_omissions(raw, *, now, max_routes=MAX_OMISSION_ROUTES):
    res = _rust_call("repair_sanitize_route_omissions", {
        "raw": raw,
        "now": float(now),
        "max_routes": int(max_routes),
    })
    return res["facts"], bool(res["dirty"])


def _keep_newest_routes(facts, max_routes=MAX_OMISSION_ROUTES):
    return _rust_call("repair_keep_newest_routes", {
        "facts": facts,
        "max_routes": int(max_routes),
    })


def _merge_newest_facts(live, stored):
    return _rust_call("repair_merge_newest_facts", {
        "live": live,
        "stored": stored,
        "max_routes": MAX_OMISSION_ROUTES,
    })


def _next_fact(previous, param, error_code, now):
    return _rust_call("repair_next_fact", {
        "previous": previous,
        "field_name": "param",
        "field_val": param,
        "error_code": error_code,
        "now": float(now),
        "ttl_s": float(OMISSION_TTL_S),
    })


def _sanitize_route_headers(raw, *, now, max_routes=MAX_HEADER_ROUTES):
    res = _rust_call("repair_sanitize_route_headers", {
        "raw": raw,
        "now": float(now),
        "max_routes": int(max_routes),
    })
    return res["facts"], bool(res["dirty"])


def _next_header_fact(previous, header, error_code, now):
    return _rust_call("repair_next_fact", {
        "previous": previous,
        "field_name": "header",
        "field_val": header,
        "error_code": error_code,
        "now": float(now),
        "ttl_s": float(HEADER_TTL_S),
    })


def _repair_persisted_omissions(cfg_path: str, now: float) -> None:
    from lib.json_store import update_json_atomic

    def _mutate(cfg):
        if not isinstance(cfg, dict):
            cfg = {}
        facts, _ = _sanitize_route_omissions(
            cfg.get(ROUTE_OMISSIONS_CONFIG_KEY), now=now)
        cfg[ROUTE_OMISSIONS_CONFIG_KEY] = facts
        return cfg

    update_json_atomic(cfg_path, _mutate, default={})


def _load_route_omissions(now: float) -> dict:
    try:
        from lib.config_dir import config_path
        cfg_path = config_path('server_config.json')
        if not os.path.isfile(cfg_path):
            return {}
        with open(cfg_path, encoding='utf-8') as handle:
            cfg = json.load(handle)
        if not isinstance(cfg, dict):
            return {}
        facts, changed = _sanitize_route_omissions(
            cfg.get(ROUTE_OMISSIONS_CONFIG_KEY), now=now)
        if changed:
            try:
                _repair_persisted_omissions(cfg_path, now)
            except Exception as error:
                logger.warning('[RequestRepair] Failed to repair learned request omissions: %s', error)
        if facts:
            logger.info('[RequestRepair] Loaded learned request omissions for %d routes', len(facts))
        return facts
    except Exception as error:
        logger.warning('[RequestRepair] Failed to load learned request omissions: %s', error)
        return {}


class _RouteOmissionStore:
    """Process-wide learned omissions, loaded lazily on first use."""

    def __init__(self):
        self._lock = threading.Lock()
        self._facts: dict[str, dict[str, dict]] | None = None

    def _snapshot(self, now: float) -> dict:
        facts = self._facts
        if facts is None:
            with self._lock:
                if self._facts is None:
                    self._facts = _load_route_omissions(now)
                facts = self._facts
        return facts

    def omitted_parameters(self, route_key: str, now: float) -> tuple:
        if not route_key:
            return ()
        facts = self._snapshot(now).get(route_key)
        if not facts:
            return ()
        return tuple(sorted(
            param for param, fact in facts.items()
            if now - fact['last_seen'] <= OMISSION_TTL_S))

    def facts_for(self, route_key: str, now: float) -> dict:
        facts = self._snapshot(now).get(route_key) or {}
        return {param: dict(fact) for param, fact in facts.items()
                if now - fact['last_seen'] <= OMISSION_TTL_S}

    def learn(self, route_key: str, param: str, error_code: str,
              now: float) -> bool:
        if (not _valid_route_key(route_key)
                or param not in REPAIRABLE_REQUEST_PARAMETERS):
            return False
        code = _valid_error_code(error_code)
        self._snapshot(now)
        with self._lock:
            facts = dict(self._facts or {})
            route_facts = dict(facts.pop(route_key, {}))
            previous = route_facts.get(param)
            is_new = (previous is None
                      or now - previous['last_seen'] > OMISSION_TTL_S)
            route_facts[param] = _next_fact(previous, param, code, now)
            facts[route_key] = route_facts
            while len(facts) > MAX_OMISSION_ROUTES:
                facts.pop(next(iter(facts)))
            self._facts = facts
        stored = self._persist(route_key, param, code, now)
        if stored is not None:
            with self._lock:
                self._facts = _merge_newest_facts(self._facts or {}, stored)
        if is_new:
            logger.info('[RequestRepair] Learned request omission: param=%s route=%s code=%s',
                        param, route_key, code or '-')
        return is_new

    def _persist(self, route_key, param, code, now):
        try:
            from lib.config_dir import config_path
            from lib.json_store import update_json_atomic
            cfg_path = config_path('server_config.json')

            def _mutate(cfg):
                if not isinstance(cfg, dict):
                    cfg = {}
                persisted, _ = _sanitize_route_omissions(
                    cfg.get(ROUTE_OMISSIONS_CONFIG_KEY), now=now)
                route_facts = persisted.pop(route_key, {})
                route_facts[param] = _next_fact(
                    route_facts.get(param), param, code, now)
                persisted[route_key] = route_facts
                persisted, _ = _sanitize_route_omissions(persisted, now=now)
                cfg[ROUTE_OMISSIONS_CONFIG_KEY] = persisted
                return cfg

            stored = update_json_atomic(cfg_path, _mutate, default={})
            return _sanitize_route_omissions(
                (stored or {}).get(ROUTE_OMISSIONS_CONFIG_KEY), now=now)[0]
        except Exception as error:
            logger.error('[RequestRepair] Failed to persist learned request omission: %s',
                         error, exc_info=True)
            return None


_ROUTE_OMISSIONS = _RouteOmissionStore()


def _load_route_headers(now):
    try:
        from lib.config_dir import config_path
        cfg_path = config_path('server_config.json')
        if not os.path.isfile(cfg_path):
            return {}
        with open(cfg_path, encoding='utf-8') as handle:
            cfg = json.load(handle)
        if not isinstance(cfg, dict):
            return {}
        facts, changed = _sanitize_route_headers(
            cfg.get(ROUTE_HEADERS_CONFIG_KEY), now=now)
        if changed:
            try:
                from lib.json_store import update_json_atomic

                def _mutate(current):
                    if not isinstance(current, dict):
                        current = {}
                    current[ROUTE_HEADERS_CONFIG_KEY] = facts
                    return current

                update_json_atomic(cfg_path, _mutate, default={})
            except Exception as error:
                logger.warning('[RequestRepair] Failed to repair learned request headers: %s', error)
        if facts:
            logger.info('[RequestRepair] Loaded learned request headers for %d routes', len(facts))
        return facts
    except Exception as error:
        logger.warning('[RequestRepair] Failed to load learned request headers: %s', error)
        return {}


class _RouteHeaderStore:
    """Process-wide learned required headers, loaded lazily on first use."""

    def __init__(self):
        self._lock = threading.Lock()
        self._facts = None

    def _snapshot(self, now):
        facts = self._facts
        if facts is None:
            with self._lock:
                if self._facts is None:
                    self._facts = _load_route_headers(now)
                facts = self._facts
        return facts

    def headers_for(self, route_key, now):
        if not route_key:
            return ()
        facts = self._snapshot(now).get(route_key) or {}
        return tuple(sorted(
            header for header, fact in facts.items()
            if now - fact['last_seen'] <= HEADER_TTL_S))

    def facts_for(self, route_key, now):
        facts = self._snapshot(now).get(route_key) or {}
        return {header: dict(fact) for header, fact in facts.items()
                if now - fact['last_seen'] <= HEADER_TTL_S}

    def learn(self, route_key, header, error_code, now):
        if (not _valid_route_key(route_key)
                or _safe_generated_header_name(header) != header):
            return False
        code = _valid_error_code(error_code)
        self._snapshot(now)
        with self._lock:
            facts = dict(self._facts or {})
            route_facts = dict(facts.pop(route_key, {}))
            previous = route_facts.get(header)
            is_new = (previous is None
                      or now - previous['last_seen'] > HEADER_TTL_S)
            route_facts[header] = _next_header_fact(
                previous, header, code, now)
            facts[route_key] = dict(
                list(route_facts.items())[-_MAX_HEADERS_PER_ROUTE:])
            while len(facts) > MAX_HEADER_ROUTES:
                facts.pop(next(iter(facts)))
            self._facts = facts
        stored = self._persist(route_key, header, code, now)
        if stored is not None:
            with self._lock:
                self._facts = _merge_newest_facts(self._facts or {}, stored)
        if is_new:
            logger.info('[RequestRepair] Learned required request header: header=%s route=%s code=%s',
                        header, route_key, code or '-')
        return is_new

    def _persist(self, route_key, header, code, now):
        try:
            from lib.config_dir import config_path
            from lib.json_store import update_json_atomic
            cfg_path = config_path('server_config.json')

            def _mutate(cfg):
                if not isinstance(cfg, dict):
                    cfg = {}
                persisted, _ = _sanitize_route_headers(
                    cfg.get(ROUTE_HEADERS_CONFIG_KEY), now=now)
                route_facts = persisted.pop(route_key, {})
                route_facts[header] = _next_header_fact(
                    route_facts.get(header), header, code, now)
                persisted[route_key] = dict(
                    list(route_facts.items())[-_MAX_HEADERS_PER_ROUTE:])
                persisted, _ = _sanitize_route_headers(persisted, now=now)
                cfg[ROUTE_HEADERS_CONFIG_KEY] = persisted
                return cfg

            stored = update_json_atomic(cfg_path, _mutate, default={})
            return _sanitize_route_headers(
                (stored or {}).get(ROUTE_HEADERS_CONFIG_KEY), now=now)[0]
        except Exception as error:
            logger.error('[RequestRepair] Failed to persist learned request header: %s',
                         error, exc_info=True)
            return None


_ROUTE_HEADERS = _RouteHeaderStore()


class _WithdrawnThinkingMemory:
    """Bounded LRU of withdrawn block digests per conversation, backed by Rust."""

    def __init__(self):
        self._ns = uuid.uuid4().hex

    def _scoped(self, conversation: str) -> str:
        return f'{self._ns}:{conversation}' if conversation else ''

    def remember(self, conversation: str, digests, now: float) -> None:
        if not conversation or not digests:
            return
        hex_digests = [d.hex() if isinstance(d, (bytes, bytearray)) else str(d)
                       for d in digests if d]
        if not hex_digests:
            return
        _rust_call("repair_withdrawn_remember", {
            "conversation": self._scoped(conversation),
            "digests": hex_digests,
            "now": float(now),
        })

    def digests(self, conversation: str, now: float) -> frozenset:
        if not conversation:
            return frozenset()
        hex_list = _rust_call("repair_withdrawn_digests", {
            "conversation": self._scoped(conversation),
            "now": float(now),
        })
        return frozenset(bytes.fromhex(h) for h in hex_list)


_WITHDRAWN_THINKING = _WithdrawnThinkingMemory()


def _withdraw_thinking(body: dict, withdrawn):
    """Copy-on-write ``body['messages']``; return ``(messages_changed, digests)``."""
    messages = body.get('messages')
    if not isinstance(messages, list):
        return 0, []
    preserve_plain_reasoning = False
    if withdrawn is not None:
        from lib.llm.route_features import body_route_profile
        from lib.model_info import model_requires_reasoning_content_replay
        preserve_plain_reasoning = model_requires_reasoning_content_replay(
            body.get('_admission_logical_model') or body.get('model') or '',
            inference_profile=body_route_profile(body))
    withdrawn_hex = (
        [d.hex() if isinstance(d, (bytes, bytearray)) else str(d) for d in withdrawn]
        if withdrawn is not None else None
    )
    res = _rust_call("repair_withdraw_thinking_messages", {
        "messages": messages,
        "withdrawn": withdrawn_hex,
        "preserve_plain_reasoning": bool(preserve_plain_reasoning),
    })
    changed = int(res.get("changed", 0))
    if changed:
        body['messages'] = [
            orig if orig == updated else updated
            for orig, updated in zip(messages, res["messages"])
        ]
    digests = [bytes.fromhex(h) for h in res.get("digests", ())]
    return changed, digests


def merge_required_request_headers(headers: dict, required) -> None:
    """Add learned/generated request headers unless the owner already set one."""
    if not isinstance(required, dict) or not required:
        return
    merged = _rust_call("repair_merge_required_headers", {
        "headers": headers,
        "required": required,
    })
    headers.clear()
    headers.update(merged)


def _assign_required_headers(body, route_key, repair_state, now):
    existing = body.get(REQUEST_HEADERS_KEY)
    values = dict(existing) if isinstance(existing, dict) else {}
    requested = set(_ROUTE_HEADERS.headers_for(route_key, now))
    if repair_state is not None:
        requested.update(repair_state.required_headers)
    for raw_header in sorted(requested):
        header = _safe_generated_header_name(raw_header)
        if not header:
            continue
        value = ''
        if repair_state is not None:
            value = repair_state.required_headers.get(header, '')
        value = value or values.get(header, '') or str(uuid.uuid4())
        values[header] = value
        if repair_state is not None:
            repair_state.required_headers.setdefault(header, value)
    if values:
        body[REQUEST_HEADERS_KEY] = values
    return values


def omit_request_parameter(body: dict, param: str) -> bool:
    """Remove one repairable parameter in place; True when the body changed."""
    param_s = str(param or "")
    candidate_keys = ('thinking',) if param_s == THINKING_DISPLAY else _PARAMETER_BODY_KEYS.get(param_s, ())
    subset = {k: body[k] for k in candidate_keys if k in body}
    if not subset:
        return False
    res = _rust_call("repair_omit_request_parameter", {"body": subset, "param": param_s})
    if not res.get("changed"):
        return False
    updated = res["body"]
    for k in candidate_keys:
        if k in updated:
            body[k] = updated[k]
        else:
            body.pop(k, None)
    return True


def apply_learned_request_facts(body: dict, *, provider_id: str = '',
                                repair_state: RequestRepairState | None = None,
                                now: float | None = None) -> dict:
    """Apply learned request shape facts before protocol translation."""
    now = time.time() if now is None else now
    route_key = request_fact_route_key(body, provider_id=provider_id)
    conversation = conversation_key(body)
    omitted = set(_ROUTE_OMISSIONS.omitted_parameters(route_key, now))
    if repair_state is not None:
        repair_state.route_key = repair_state.route_key or route_key
        repair_state.conversation_key = (repair_state.conversation_key
                                         or conversation)
        omitted.update(repair_state.omitted_parameters)
    removed = [param for param in sorted(omitted)
               if omit_request_parameter(body, param)]
    if removed:
        logger.debug('[RequestRepair] Omitted learned parameters %s', ','.join(removed))
    required_headers = _assign_required_headers(
        body, route_key, repair_state, now)
    if repair_state is not None and repair_state.thinking_withdrawn:
        _withdraw_thinking(body, None)
        return required_headers
    withdrawn = _WITHDRAWN_THINKING.digests(conversation, now)
    if withdrawn:
        _withdraw_thinking(body, withdrawn)
    return required_headers


def repair_rejected_request(body: dict, error: Exception,
                            state: RequestRepairState, *,
                            provider_id: str = '', log_prefix: str = '',
                            now: float | None = None) -> str:
    """Repair ``body`` in place for one typed rejection; return restart reason."""
    now = time.time() if now is None else now
    if isinstance(error, UnsupportedRequestParameterError):
        param = error.param
        if (param not in REPAIRABLE_REQUEST_PARAMETERS
                or param in state.omitted_parameters):
            return ''
        if not omit_request_parameter(body, param):
            return ''
        state.omitted_parameters.add(param)
        _ROUTE_OMISSIONS.learn(
            state.route_key or request_fact_route_key(
                body, provider_id=provider_id),
            param, error.error_code, now)
        logger.warning('%s Retrying without unsupported optional parameter %s', log_prefix, param)
        return f'request repair: omit unsupported parameter {param}'
    if isinstance(error, MissingRequestHeaderError):
        header = _safe_generated_header_name(error.header)
        if not header or header in state.required_headers:
            return ''
        headers = body.get(REQUEST_HEADERS_KEY)
        headers = dict(headers) if isinstance(headers, dict) else {}
        value = headers.get(header) or str(uuid.uuid4())
        headers[header] = value
        body[REQUEST_HEADERS_KEY] = headers
        state.required_headers[header] = value
        _ROUTE_HEADERS.learn(
            state.route_key or request_fact_route_key(
                body, provider_id=provider_id),
            header, error.error_code, now)
        logger.warning('%s Retrying with generated required request header %s', log_prefix, header)
        return f'request repair: add required header {header}'
    if isinstance(error, ThinkingBlockBindingError):
        if state.thinking_withdrawn:
            return ''
        changed, digests = _withdraw_thinking(body, None)
        if not changed:
            return ''
        state.thinking_withdrawn = True
        _WITHDRAWN_THINKING.remember(
            state.conversation_key or conversation_key(body), digests, now)
        logger.warning('%s Withdrew thinking history from %d assistant '
                       'message(s) after a binding mismatch — retrying',
                       log_prefix, changed)
        return 'request repair: withdraw bound thinking blocks'
    return ''
