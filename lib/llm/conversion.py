"""Local protocol conversion checks; no provider I/O or persisted state (Rust-backed)."""
from dataclasses import dataclass, field
import hashlib
from itertools import islice
import json
import math

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.llm_errors import LocalRequestPreparationError


@dataclass(frozen=True)
class ConversionResult:
    """Checked conversion: no payload on failure; fixed-code diagnostics only."""

    payload: dict | None
    validation_issues: tuple[str, ...] = ()
    permitted_conversion_losses: dict[str, int] = field(default_factory=dict)
    tool_name_reverse: dict[str, str] = field(default_factory=dict)

    def require_payload(self):
        if self.validation_issues:
            raise ProtocolConversionError(self.validation_issues[0])
        return self.payload


def checked_conversion(convert, body, **kwargs):
    """Run a focused adapter on the canonical body, retaining bounded losses."""
    try:
        converted = convert(body, **kwargs)
        payload, reverse = converted if isinstance(converted, tuple) else (converted, {})
        return ConversionResult(payload, (), dict(payload.get('_conversion_report', {})), reverse)
    except ProtocolConversionError as exc:
        return ConversionResult(None, (exc.code,))


class ProtocolConversionError(LocalRequestPreparationError, ValueError):
    """Invalid local request, neutral to upstream health like other ValueErrors."""

    def __init__(self, code):
        self.code = code
        super().__init__('protocol_conversion:' + code)


def _call_conversion(op, payload, *, strict_json=False, invalid_code='tool_arguments_invalid_json'):
    try:
        return _rust_call(op, payload, strict_json=strict_json)
    except RustRpcError as exc:
        raise ProtocolConversionError(exc.code or invalid_code) from None
    except (TypeError, ValueError, RecursionError):
        raise ProtocolConversionError(invalid_code) from None


def _invalid_constant(_value):
    raise ValueError('nonfinite_json')


_ARGUMENT_JSON_LOADS = json.loads
_ARGUMENT_JSON_DECODER = json.JSONDecoder
_ARGUMENT_JSON_DECODE = json.JSONDecoder.decode
_ARGUMENT_JSON_RAW_DECODE = json.JSONDecoder.raw_decode


def object_arguments(value):
    """Decode once; preserve shape, numeric and custom-carrier failure policy."""
    if not isinstance(value, (str, dict)):
        raise ProtocolConversionError('tool_arguments_object_required')
    trusted = False
    nonfinite = False
    if isinstance(value, str):
        encoded = value
        trusted = (json.loads is _ARGUMENT_JSON_LOADS
                   and json.JSONDecoder is _ARGUMENT_JSON_DECODER
                   and json.JSONDecoder.decode is _ARGUMENT_JSON_DECODE
                   and json.JSONDecoder.raw_decode is _ARGUMENT_JSON_RAW_DECODE)

        def argument_float(text):
            nonlocal nonfinite
            number = float(text)
            if not math.isfinite(number):
                nonfinite = True
            return number

        try:
            if trusted:
                try:
                    value = json.loads(encoded, parse_constant=_invalid_constant,
                                       parse_float=argument_float)
                except RecursionError:
                    trusted = False
                    value = json.loads(encoded, parse_constant=_invalid_constant)
            else:
                value = json.loads(encoded, parse_constant=_invalid_constant)
        except (ValueError, TypeError, RecursionError):
            raise ProtocolConversionError('tool_arguments_invalid_json') from None
    if not isinstance(value, dict):
        raise ProtocolConversionError('tool_arguments_object_required')
    if trusted:
        if nonfinite:
            raise ProtocolConversionError('tool_arguments_invalid_json')
        return value
    try:
        json.dumps(value, allow_nan=False)
    except (ValueError, TypeError, RecursionError):
        raise ProtocolConversionError('tool_arguments_invalid_json') from None
    return value


RESPONSES_NATIVE_TOOLS = frozenset({
    'web_search', 'web_search_preview', 'file_search', 'computer_use_preview',
    'computer', 'code_interpreter', 'image_generation', 'local_shell', 'shell',
    'apply_patch', 'mcp', 'tool_search', 'namespace',
    'programmatic_tool_calling',
})

_VALID_MESSAGE_KEY = ('conversion', 'valid-message')
REPORT_COUNT_LIMIT = 2147483647


def validate_request(body, protocol, *, validated_messages=0):
    """Reject unrepresentable canonical data before translators can drop it."""
    if not isinstance(body, dict):
        raise ProtocolConversionError('request_object_required')
    messages = body.get('messages', [])
    envelope = {k: body[k] for k in ('tools', 'parallel_tool_calls', 'tool_choice', 'output_config') if k in body}
    envelope['messages'] = [] if isinstance(messages, list) else messages
    _call_conversion("conversion_validate_request_envelope", {
        "body": envelope,
        "protocol": str(protocol),
    })
    for msg in islice(messages, validated_messages, None):
        if is_settled(msg):
            key = (_VALID_MESSAGE_KEY, protocol)
            if memo_get(msg, key) is None:
                _validate_message(msg, protocol)
                memo_put(msg, key, True)
        else:
            _validate_message(msg, protocol)


def _validate_message(msg, protocol):
    if not isinstance(msg, dict):
        raise ProtocolConversionError('message_object_required')
    _call_conversion("conversion_validate_message", {
        "message": msg,
        "protocol": str(protocol),
    }, strict_json=True)


def stop_sequences(body):
    """Normalize canonical/native stop aliases without silently weakening them."""
    sub = {k: body[k] for k in ('stop', 'stop_sequences') if k in body}
    return _call_conversion("conversion_stop_sequences", {"body": sub}, invalid_code='stop_sequences_invalid')


def validate_native_blocks(blocks):
    if not isinstance(blocks, list):
        raise ProtocolConversionError('native_content_list_required')
    _call_conversion("conversion_validate_native_blocks", {"blocks": blocks}, strict_json=True)


def conversion_report(body, protocol, *, replay_reasoning=False, replay_types=frozenset(),
                      replay_unsigned_reasoning=False):
    messages = body.get('messages', [])
    return _call_conversion("conversion_report", {
        "messages": messages,
        "protocol": str(protocol),
        "replay_reasoning": bool(replay_reasoning),
        "replay_types": sorted(replay_types),
        "replay_unsigned_reasoning": bool(replay_unsigned_reasoning),
    }, invalid_code='native_content_invalid')


def reasoning_omitted(msg, protocol, *, replay_reasoning=False,
                      replay_unsigned_reasoning=False):
    """Whether ``msg``'s reasoning text is optional and left off ``protocol``."""
    return bool(_call_conversion("conversion_reasoning_omitted", {
        "message": msg,
        "protocol": str(protocol),
        "replay_reasoning": bool(replay_reasoning),
        "replay_unsigned_reasoning": bool(replay_unsigned_reasoning),
    }))


def message_losses(msg, protocol, *, replay_reasoning=False, replay_types=frozenset()):
    """The report codes ``msg`` adds on ``protocol``, in order."""
    return _call_conversion("conversion_message_losses", {
        "message": msg,
        "protocol": str(protocol),
        "replay_reasoning": bool(replay_reasoning),
        "replay_types": sorted(replay_types),
    }, invalid_code='native_content_invalid')


def tool_name_reverse(body):
    """Reserve all short names before assigning bounded, collision-checked aliases."""
    names = set()

    def add(name):
        if not isinstance(name, str) or not name:
            raise ProtocolConversionError('tool_name_invalid')
        names.add(name)

    for tool in body.get('tools') or []:
        if tool.get('type') == 'function':
            add(tool['function'].get('name'))
    for msg in body.get('messages', []):
        for call in msg.get('tool_calls') or []:
            add(call['function'].get('name'))
    choice = body.get('tool_choice')
    if isinstance(choice, dict) and choice.get('type') == 'function':
        add((choice.get('function') or {}).get('name'))
    names.update(str(n) for n in body.get('_frontend_selected_tool_names') or [])
    names.update(str(n) for n in body.get('_tool_namespace_by_name') or {})
    occupied = {n for n in names if len(n) <= 64}
    reverse = {}
    for name in sorted(names):
        if len(name) <= 64:
            continue
        for attempt in range(len(names) + 1):
            digest = hashlib.sha256((str(attempt) + ':' + name).encode()).hexdigest()[:24]
            alias = name[:39] + '_' + digest
            if alias not in occupied:
                occupied.add(alias)
                reverse[alias] = name
                break
        else:
            raise ProtocolConversionError('tool_name_collision')
    return reverse
