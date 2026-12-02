"""Compile immutable JSON reasoning intent to one destination's wire contract (Rust-backed)."""
import copy

from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.llm_errors import LocalRequestPreparationError

SAMPLING = ('temperature', 'top_p', 'top_k', 'presence_penalty',
            'frequency_penalty', 'stop')
WIRE = ('thinking', 'enable_thinking', 'reasoning_split', 'reasoning_effort', 'effort')
_RESTORABLE_DEPTHS = ('off', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'lowest', 'enabled', 'none')
_RANKED_DEPTHS = ('minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra')
_BUILTIN_FORMATS = frozenset((
    'none', 'thinking_type', 'enable_thinking',
    'reasoning_effort', 'reasoning_split', 'chat_template_kwargs',
))
_REASONING_BODY_KEYS = frozenset((
    *WIRE, *SAMPLING, 'reasoning', 'output_config', 'chat_template_kwargs',
    '_reasoning_intent', '_reasoning_pending', '_reasoning_resolution',
    '_route_inference_profile', '_inference_profile',
))


class ReasoningContractError(LocalRequestPreparationError, ValueError):
    """Bounded pre-provider incompatibility; never contains caller content."""
    def __init__(self, kind, details=''):
        self.kind = str(kind)[:64]
        self.details = str(details)[:160]
        super().__init__(f'{self.kind}: {self.details}')


def _call_reasoning(op, payload, *, strict_json=False):
    try:
        return _rust_call(op, payload, strict_json=strict_json)
    except RustRpcError as exc:
        if exc.error_type == 'ReasoningContractError' or exc.code:
            raise ReasoningContractError(exc.code or 'invalid_intent', str(exc)) from None
        raise
    except (TypeError, ValueError, RecursionError):
        raise ReasoningContractError('invalid_intent', 'reasoning intent is invalid') from None


def _reasoning_subset(body, *, include_messages_flag=False):
    sub = {k: body[k] for k in _REASONING_BODY_KEYS if k in body}
    if include_messages_flag:
        has_rc = any(
            isinstance(m, dict) and m.get('reasoning_content')
            for m in (body.get('messages') or ())
        )
        if has_rc:
            sub['messages'] = [{'reasoning_content': '1'}]
    return sub


def _apply_subset_diff(body, before_keys, after, *, ignore_keys=()):
    for k in before_keys:
        if k not in after and k not in ignore_keys:
            body.pop(k, None)
    for k, v in after.items():
        if k not in ignore_keys:
            body[k] = v


def capture_intent(*, thinking_enabled=None, thinking_depth=None, effort=None,
                   preset='medium', temperature=1.0, extra=None):
    extra_sub = _reasoning_subset(extra) if isinstance(extra, dict) else extra
    return _call_reasoning("reasoning_capture_intent", {
        "thinking_enabled": thinking_enabled,
        "thinking_depth": thinking_depth,
        "effort": effort,
        "preset": preset,
        "temperature": temperature,
        "extra": extra_sub,
    }, strict_json=True)


def native_reasoning_effort(body):
    """Read all native spellings once; no alias silently shadows another."""
    sub = {k: body[k] for k in ('effort', 'reasoning_effort', 'reasoning', 'output_config') if k in body}
    return _call_reasoning("reasoning_native_effort", {"body": sub})


def native_intent(body):
    """One-time compatibility ingress; none is off, minimal is exact effort."""
    sub = _reasoning_subset(body)
    return _call_reasoning("reasoning_native_intent", {"body": sub})


def _validate_intent(intent):
    """Only bounded generation inputs may be restored; never routing/body fields."""
    _call_reasoning("reasoning_validate_intent", {"intent": intent}, strict_json=True)


def _clear(body):
    keys = [k for k in (*WIRE, *SAMPLING, 'reasoning', 'output_config', 'chat_template_kwargs') if k in body]
    if not keys:
        return
    sub = {k: body[k] for k in keys}
    cleaned = _call_reasoning("reasoning_clear_fields", {"body": sub})
    _apply_subset_diff(body, keys, cleaned)


def resolve_reasoning_control(reasoning, mode, value=None, *, strict=True):
    """Resolve a declared control without executing plugins or reading model names."""
    fmt = reasoning.get('wire_format', 'none') if isinstance(reasoning, dict) else 'none'
    plugin_registered = False
    if fmt not in _BUILTIN_FORMATS:
        from lib.llm_dispatch.provider_registry import get_dialect
        plugin_registered = get_dialect(fmt) is not None
    res = _call_reasoning("reasoning_resolve_control", {
        "reasoning": reasoning if isinstance(reasoning, dict) else {},
        "mode": str(mode),
        "value": value,
        "plugin_registered": plugin_registered,
    })
    return res["mode"], bool(res["enabled"]), res.get("value"), res["param"]


def clamp_reasoning_depth(selectable, depth):
    """Restore against final executable controls, after route intersection."""
    return _call_reasoning("reasoning_clamp_depth", {
        "selectable": list(selectable),
        "depth": str(depth),
    })


def reasoning_depth_restoration(selectable):
    """Bounded server projection; the browser applies this table, never ranks."""
    return _call_reasoning("reasoning_depth_restoration", {"selectable": list(selectable)})


def _apply_sampling(body, sampling, mode):
    if not sampling:
        return
    keys = set(SAMPLING) | set(sampling.get('omit_params', ())) | set(sampling.get('omit', ()))
    present = [k for k in keys if k in body]
    sub = {k: body[k] for k in present}
    updated = _call_reasoning("reasoning_apply_sampling", {
        "body": sub,
        "sampling": sampling,
        "mode": str(mode),
    })
    _apply_subset_diff(body, present, updated)


def defer_reasoning_compilation(body):
    """Stage a canonical intent when no destination is bound; never a wire body."""
    sub = _reasoning_subset(body)
    before = list(sub.keys())
    updated = _call_reasoning("reasoning_defer_compilation", {"body": sub}, strict_json=True)
    _apply_subset_diff(body, before, updated)
    return body


def compile_reasoning(body, model, *, inference_profile=None, thinking_format=''):
    """Commit a fresh destination projection only after successful compilation."""
    working = dict(body)
    if inference_profile is not None:
        from lib.model_routing.inference import validate_inference_profile
        from lib.model_routing.domain import ModelRoutingError
        try:
            inference_profile = validate_inference_profile(inference_profile)
        except ModelRoutingError:
            raise ReasoningContractError('invalid_profile', 'destination profile is invalid') from None
        working['_route_inference_profile'] = inference_profile
    else:
        working.pop('_route_inference_profile', None)

    r = (inference_profile or {}).get('reasoning', {})
    fmt = r.get('wire_format') or thinking_format
    legacy_unconfigured = not r.get('support')

    if inference_profile is not None and not legacy_unconfigured and (not fmt or fmt in _BUILTIN_FORMATS):
        working.pop('_inference_profile', None)
        include_msgs = r.get('preserve_history') == 'clear_thinking_false'
        sub = _reasoning_subset(working, include_messages_flag=include_msgs)
        before = [k for k in sub if k != 'messages']
        # Also include any custom keys named in sampling.omit / omit_params so Rust can pop them
        sampling_cfg = inference_profile.get('sampling', {})
        extra_omit_keys = [
            k for k in (set(sampling_cfg.get('omit_params', ())) | set(sampling_cfg.get('omit', ())))
            if k in working and k not in sub
        ]
        for k in extra_omit_keys:
            sub[k] = working[k]
            before.append(k)
        # Include custom effort_field if present on working
        ef = r.get('effort_field')
        if ef and ef in working and ef not in sub:
            sub[ef] = working[ef]
            before.append(ef)
        updated = _call_reasoning("reasoning_compile_configured", {
            "body": sub,
            "inference_profile": inference_profile,
        }, strict_json=True)
        _apply_subset_diff(working, before, updated, ignore_keys=('messages',))
        working.pop('_reasoning_pending', None)
        body.clear()
        body.update(working)
        return body

    if fmt and fmt not in _BUILTIN_FORMATS:
        working = copy.deepcopy(working)
    working.pop('_inference_profile', None)
    _compile_legacy_or_plugin(working, model, inference_profile=inference_profile, thinking_format=thinking_format)
    working.pop('_reasoning_pending', None)
    body.clear()
    body.update(working)
    return body


def _compile_legacy_or_plugin(body, model, *, inference_profile, thinking_format):
    if '_reasoning_intent' not in body:
        body['_reasoning_intent'] = native_intent(body)
    _validate_intent(body['_reasoning_intent'])
    intent = copy.deepcopy(body['_reasoning_intent'])
    body['_reasoning_intent'] = intent
    mode, value = intent['mode'], intent.get('value')
    requested = mode
    _clear(body)
    body.update(copy.deepcopy(intent.get('sampling', {})))
    source = 'profile' if inference_profile is not None else 'legacy'
    effective, reason = mode, 'matched'
    r = (inference_profile or {}).get('reasoning', {})
    legacy_unconfigured = not r.get('support')
    if inference_profile is None or legacy_unconfigured:
        from lib.llm._reasoning_legacy import apply_legacy
        source = 'legacy'
        thinking_format = r.get('wire_format') or thinking_format
        try:
            legacy_value = value or 'medium'
            if mode == 'preset' and not intent.get('strict') and legacy_value in {
                    'opus', 'qwen', 'gemini', 'minimax', 'doubao', 'off', 'low'}:
                legacy_value = 'medium'
            if mode != 'default':
                temperature = body.pop('temperature', 1.0)
                apply_legacy(body, model, thinking_format, mode != 'off',
                             temperature, legacy_value)
        except Exception as exc:
            raise ReasoningContractError('plugin_failure', 'compatibility dialect failed') from exc
        actual = native_intent(body)
        if mode == 'off' and actual['mode'] != 'off':
            effective, reason = actual['mode'], 'disable_not_verified'
            if inference_profile is not None and intent.get('strict'):
                raise ReasoningContractError('cannot_disable', 'destination cannot guarantee reasoning off')
        if inference_profile is not None and intent.get('strict'):
            if mode == 'exact' and (actual['mode'] != 'exact' or actual['value'] != value):
                raise ReasoningContractError('unsupported_effort', 'destination cannot represent exact effort')
            if mode in {'enabled', 'lowest', 'preset'} and actual['mode'] in {'off', 'default'}:
                raise ReasoningContractError('unsupported_reasoning', 'destination reasoning support is not declared')
    else:
        fmt = r.get('wire_format', 'none')
        support = r.get('support', 'unknown')
        if mode == 'off' and not intent.get('strict') and support == 'unknown':
            mode, effective, reason = 'default', 'default', 'disable_not_verified'
        fmt, enabled, resolved, mode = resolve_reasoning_control(
            r, mode, value, strict=bool(intent.get('strict', True)))
        if requested != 'default' and mode == 'default' and r.get('effort_knowledge') == 'undocumented':
            effective, reason = 'default', 'effort_undocumented_fell_back_to_default'
        if requested == 'off' and enabled and reason == 'matched':
            effective, reason = 'lowest', 'disable_unavailable_fell_back_to_lowest'
        elif requested == 'preset' and value is not None and resolved != value and reason == 'matched':
            effective, reason = 'preset', 'preset_clamped_to_representable'
        if mode != 'default' and support != 'unsupported':
            from lib.llm_dispatch.provider_registry import get_dialect
            plugin = get_dialect(fmt)
            if plugin is None:
                raise ReasoningContractError('unknown_dialect', 'destination dialect is not registered')
            try:
                plugin.apply_build(body, thinking_enabled=enabled, temperature=body.get('temperature'), model=model, effort=resolved)
            except Exception as exc:
                raise ReasoningContractError('plugin_failure', 'destination dialect failed') from exc
            if resolved is not None and (enabled or fmt == 'reasoning_effort'):
                body[r.get('effort_field', 'reasoning_effort')] = resolved
    _apply_sampling(body, (inference_profile or {}).get('sampling', {}), mode)
    budget = intent.get('budget_tokens')
    if budget is not None:
        thinking = body.get('thinking')
        if (mode in ('off', 'default') or not isinstance(thinking, dict)
                or thinking.get('type') != 'enabled'):
            raise ReasoningContractError('unrepresentable_budget', 'destination cannot represent an explicit reasoning budget')
        if not r.get('min_budget_tokens', 1) <= budget <= r.get('max_budget_tokens', 1000000):
            raise ReasoningContractError('unsupported_budget', 'requested reasoning budget exceeds destination bounds')
        thinking['budget_tokens'] = budget
    actual = native_intent(body)
    body['_reasoning_resolution'] = {
        'requested': requested, 'effective': effective,
        'source': source, 'reason': reason,
        'requestedValue': str(value) if value is not None else '',
        'actualMode': actual['mode'],
        'actualValue': str(actual.get('value') or ''),
    }
    return body
