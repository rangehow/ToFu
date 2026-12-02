"""Single-source tool contracts and deterministic provider compilation (pure-Rust backed)."""

from __future__ import annotations

import copy
import json
import math
from dataclasses import dataclass, field
from typing import Any, Iterable, Literal, Mapping

from lib.tools import _rust_bridge as _bridge

ToolPermission = Literal["read", "write", "approval", "external"]
ToolIdempotency = Literal["read_only", "idempotent", "non_idempotent"]
ToolResultRecovery = Literal["artifact", "source", "none"]
ToolEffectRecovery = Literal["read_only", "idempotent", "reconcile"]
MAX_DECODED_RESULT_SCHEMA_BYTES = 32768
DISPLAY_TEXT_ELLIPSIS = "…"

_PROVIDER_OMITTED_TOOL_FIELDS = frozenset({"decoded_result_schema"})

RETIRED_ARGUMENTS: dict[str, frozenset[str]] = {
    "execute": frozenset({"execution"}),
    "search_memories": frozenset({"top_k"}),
    "search_skills": frozenset({"limit"}),
    "read_tool_artifact": frozenset({"limit"}),
    "search_tool_artifact": frozenset({"limit"}),
    "edit_file": frozenset({"atomic"}),
    "timer_create": frozenset({"poll_interval"}),
}

NEVER_CLAMP_PARAMS: dict[str, frozenset[str]] = {
    "get_conversation": frozenset({"before"}),
    "update_task_progress": frozenset({"expected_revision"}),
    "dispatch_project_assignment": frozenset({"expected_revision"}),
    "review_project_work": frozenset({"result_revision", "acceptance_results"}),
    "delegate_project_work": frozenset({
        "max_tokens", "max_model_requests", "max_tool_calls",
        "dependencies", "rework_of",
    }),
}

DISPLAY_TEXT_PARAMS: dict[str, frozenset[str]] = {
    "create_conversation": frozenset({"title"}),
    "delegate_project_work": frozenset({"title"}),
    "edit_file": frozenset({"description"}),
    "report_to_user": frozenset({"title"}),
}

LONG_CONTENT_PARAMS: dict[str, frozenset[str]] = {
    "report_to_user": frozenset({"message"}),
    "send_project_message": frozenset({"content"}),
}


def _long_content_paths(tool_name: str) -> frozenset[str]:
    return frozenset(f"$.{key}" for key in LONG_CONTENT_PARAMS.get(tool_name, ()))


def _clone_contract_value(value: Any, memo: dict[int, Any] | None = None) -> Any:
    if type(value) in (str, int, float, bool, type(None)):
        return value
    if memo is None:
        memo = {}
    identity = id(value)
    if identity in memo:
        return memo[identity]
    if type(value) is dict:
        cloned: dict[Any, Any] = {}
        memo[identity] = cloned
        cloned.update(
            (_clone_contract_value(k, memo), _clone_contract_value(v, memo))
            for k, v in value.items()
        )
        return cloned
    if type(value) is list:
        cloned_list: list[Any] = []
        memo[identity] = cloned_list
        cloned_list.extend(_clone_contract_value(item, memo) for item in value)
        return cloned_list
    return copy.deepcopy(value, memo)


def provider_tool_definitions(tools: Any) -> list[Any]:
    """Return provider-safe declarations; harness metadata stays local."""
    if not tools:
        return []
    items = list(tools)
    res = _bridge.call('provider_tool_definitions', {'tools': items}, sanitize=True)
    if not res.get('changed'):
        return items
    projected = list(res['tools'])
    return [orig if orig == proj else proj for orig, proj in zip(items, projected)]


def _encode_decoded_result_schema(value: Any) -> str:
    if not isinstance(value, Mapping):
        raise ValueError("decoded_result_schema must be an object")
    try:
        # Freeze producer snapshot first (handles non-str keys, mixed keys, UserDict,
        # NaN/Inf, cycles, and concurrent mutation consistently with Python JSON).
        frozen = json.dumps(
            dict(value),
            ensure_ascii=True,
            sort_keys=True,
            separators=(',', ':'),
            allow_nan=False,
        )
    except (TypeError, RecursionError) as error:
        raise ValueError("decoded_result_schema must be finite JSON") from error
    return str(_bridge.call('encode_decoded_result_schema', {'value': json.loads(frozen)}, strict=True))


def clone_decoded_result_schema(value: Any) -> dict[str, Any]:
    """Freeze producer-declared decoded JSON metadata; never infer from output."""
    try:
        return json.loads(_encode_decoded_result_schema(value))
    except (TypeError, RecursionError) as error:
        raise ValueError("decoded_result_schema must be finite JSON") from error


def serialize_decoded_result_schema(value: Any) -> str:
    """Render the canonical declaration via pure-Rust canonical JSON encoding."""
    return _encode_decoded_result_schema(value)


def decoded_result_description(description: str, serialized_schema: str) -> str:
    """Frame an already validated declaration identically on every tool surface."""
    return str(
        _bridge.call(
            'decoded_result_description',
            {'description': str(description), 'serialized_schema': str(serialized_schema)},
        )
    )


class ToolContractError(ValueError):
    """Stable validation error suitable for a short model retry hint."""

    def __init__(self, code: str, message: str, *, path: str = "$",
                 retryable: bool = True,
                 next_action: str = "Match arguments_schema and retry."):
        super().__init__(message)
        self.code = code
        self.path = path
        self.retryable = retryable
        self.next_action = next_action

    def to_dict(self) -> dict[str, Any]:
        return {
            "code": self.code,
            "message": str(self),
            "path": self.path,
            "retryable": self.retryable,
            "nextAction": self.next_action,
        }


# Canonical error codes emitted by pure-Rust `tofu_tools::contracts` and
# indexed statically by `tofu-xtask` (`pub enum ToolContractCode`).
def _contract_error_code_anchors() -> tuple[ToolContractError, ...]:
    return (
        ToolContractError("invalid_argument_length", ""),
        ToolContractError("invalid_argument_type", ""),
        ToolContractError("invalid_argument_value", ""),
        ToolContractError("invalid_tool_contract", ""),
        ToolContractError("missing_required_arguments", ""),
        ToolContractError("too_few_items", ""),
        ToolContractError("too_many_items", ""),
        ToolContractError("tool_contract_unavailable", ""),
        ToolContractError("unknown_arguments", ""),
    )


@dataclass(frozen=True)
class ToolErrorContract:
    code: str
    retryable: bool
    next_action: str


@dataclass(frozen=True)
class ToolContractV2:
    """Provider-neutral authority compiled into every tool representation."""

    name: str
    parameters: Mapping[str, Any]
    model_description: str
    search_metadata: tuple[str, ...] = ()
    detailed_help: str = ""
    permission: ToolPermission = "read"
    idempotency: ToolIdempotency = "read_only"
    errors: tuple[ToolErrorContract, ...] = ()
    ptc_eligible: bool = False
    namespace: str = "general"
    result_recovery: ToolResultRecovery = "artifact"
    decoded_result_schema: Mapping[str, Any] | None = None
    shell_command_argument: str | None = None
    effect_recovery: ToolEffectRecovery | None = None
    contract_version: str = field(default="tofu.tool-contract/v2", init=False)

    def __post_init__(self) -> None:
        if not isinstance(self.parameters, Mapping):
            raise ValueError("tool contract parameters must be an object")
        decoded = (
            clone_decoded_result_schema(self.decoded_result_schema)
            if self.decoded_result_schema is not None
            else None
        )
        res = _bridge.call(
            'validate_and_resolve_contract',
            {
                'name': self.name if isinstance(self.name, str) else '',
                'parameters': dict(self.parameters),
                'permission': self.permission,
                'idempotency': self.idempotency,
                'ptc_eligible': bool(self.ptc_eligible),
                'result_recovery': self.result_recovery,
                'decoded_result_schema': decoded,
                'shell_command_argument': self.shell_command_argument,
                'effect_recovery': self.effect_recovery,
            },
            sanitize=True,
        )
        if decoded is not None:
            object.__setattr__(self, 'decoded_result_schema', res['decoded_result_schema'])
        object.__setattr__(self, 'effect_recovery', res['effect_recovery'])

    def provider_schema(self) -> dict[str, Any]:
        """Compile the short, cache-stable provider function schema."""
        result = {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.model_description.strip(),
                "parameters": _clone_contract_value(dict(self.parameters)),
            },
        }
        if self.decoded_result_schema is not None:
            result['decoded_result_schema'] = _clone_contract_value(
                self.decoded_result_schema)
        return result

    def search_document(self) -> dict[str, Any]:
        """Compile private rich metadata returned only after discovery."""
        return dict(
            _bridge.call(
                'build_search_document',
                {
                    'name': self.name,
                    'parameters': dict(self.parameters),
                    'model_description': self.model_description,
                    'search_metadata': list(self.search_metadata),
                    'detailed_help': self.detailed_help,
                    'permission': self.permission,
                    'idempotency': self.idempotency,
                    'errors': [
                        {'code': e.code, 'retryable': e.retryable, 'nextAction': e.next_action}
                        for e in self.errors
                    ],
                    'ptc_eligible': self.ptc_eligible,
                    'namespace': self.namespace,
                    'result_recovery': self.result_recovery,
                    'decoded_result_schema': self.decoded_result_schema,
                    'shell_command_argument': self.shell_command_argument,
                    'effect_recovery': self.effect_recovery,
                },
                sanitize=True,
            )
        )

    def validate_arguments(self, value: Any) -> dict[str, Any]:
        _reject_non_json_argument(value)
        return dict(
            _bridge.call(
                'validate_contract_arguments',
                {
                    'tool_name': self.name,
                    'parameters': dict(self.parameters),
                    'value': value,
                },
                strict=True,
            )
        )


def _reject_non_json_argument(value: Any, path: str = "$") -> None:
    if value is None or isinstance(value, (bool, int, str)):
        return
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ToolContractError(
                "invalid_argument_type",
                f"Argument at {path} must be finite JSON, got non-finite number.",
                path=path,
            )
        return
    if isinstance(value, list):
        for i, item in enumerate(value):
            _reject_non_json_argument(item, f"{path}[{i}]")
        return
    if isinstance(value, dict):
        for k, v in value.items():
            if not isinstance(k, str):
                raise ToolContractError(
                    "invalid_argument_type",
                    f"Argument object keys at {path} must be strings.",
                    path=path,
                )
            _reject_non_json_argument(v, f"{path}.{k}")
        return
    raise ToolContractError(
        "invalid_argument_type",
        f"Argument at {path} must be JSON, got {type(value).__name__}.",
        path=path,
    )


def tool_schema_name(tool: Any) -> str:
    """The name of a provider tool schema in either wire dialect."""
    if not isinstance(tool, Mapping):
        return ''
    return str(_bridge.call('tool_schema_name', {'tool': dict(tool)}, sanitize=True))


def json_type_name(value: Any) -> str:
    """JSON Schema type name of a decoded argument, for type refusals."""
    if isinstance(value, float) and not math.isfinite(value):
        return "non-finite number"
    if not isinstance(value, (type(None), bool, int, float, str, list, dict)):
        return type(value).__name__
    return str(_bridge.call('json_type_name', {'value': value}, strict=True))


def _matches_type(value: Any, expected: str) -> bool:
    if isinstance(value, float) and not math.isfinite(value):
        return False
    if not isinstance(value, (type(None), bool, int, float, str, list, dict)):
        return False
    return bool(_bridge.call('matches_type', {'value': value, 'expected': expected}, strict=True))


def _validate(
    value: Any,
    schema: Mapping[str, Any],
    *,
    path: str = "$",
    content_paths: frozenset[str] = frozenset(),
    allowed_extras: frozenset[str] = frozenset(),
) -> Any:
    _reject_non_json_argument(value, path)
    return _bridge.call(
        'validate_schema_value',
        {
            'value': value,
            'schema': dict(schema),
            'path': path,
            'content_paths': sorted(content_paths),
            'allowed_extras': sorted(allowed_extras),
        },
        strict=True,
    )


def adapt_legacy_tool_contract(
    schema: Mapping[str, Any], *, namespace: str = "general",
    search_metadata: tuple[str, ...] = (), permission: ToolPermission = "read",
    idempotency: ToolIdempotency = "read_only", ptc_eligible: bool = False,
    result_recovery: ToolResultRecovery = "artifact",
    shell_command_argument: str | None = None,
    effect_recovery: ToolEffectRecovery | None = None,
) -> ToolContractV2:
    """Read-only compatibility adapter for existing provider schemas."""
    function = schema.get("function") if isinstance(schema, Mapping) else None
    function = function if isinstance(function, Mapping) else schema
    name = str((function or {}).get("name") or "")
    description = str((function or {}).get("description") or "")
    parameters = (function or {}).get("parameters")
    if not isinstance(parameters, Mapping):
        parameters = {
            "type": "object", "properties": {},
            "additionalProperties": False,
        }
    return ToolContractV2(
        name=name,
        parameters=parameters,
        model_description=description,
        search_metadata=search_metadata,
        detailed_help=description,
        permission=permission,
        idempotency=idempotency,
        ptc_eligible=ptc_eligible,
        namespace=namespace,
        result_recovery=result_recovery,
        decoded_result_schema=schema.get('decoded_result_schema') if isinstance(schema, Mapping) else None,
        shell_command_argument=shell_command_argument,
        effect_recovery=effect_recovery,
    )


def compile_execution_contract_documents(
    schemas: Iterable[Mapping[str, Any]], *,
    authoritative_documents_by_name: Mapping[str, Any] | None = None,
    namespace: str = "general",
) -> dict[str, dict[str, Any]]:
    """Compile the exact execution surface into v2 contract documents."""
    return dict(
        _bridge.call(
            'compile_execution_contract_documents',
            {
                'schemas': [dict(s) if isinstance(s, Mapping) else s for s in schemas],
                'authoritative_documents_by_name': (
                    dict(authoritative_documents_by_name)
                    if authoritative_documents_by_name is not None
                    else None
                ),
                'namespace': namespace,
            },
            sanitize=True,
        )
    )


def validate_tool_arguments_from_documents(
    documents_by_name: Mapping[str, Any] | None,
    tool_name: str,
    value: Any,
) -> dict[str, Any]:
    """Validate one call against its request-owned ToolContractV2 document."""
    if documents_by_name is None:
        if not isinstance(value, dict):
            raise ToolContractError(
                "invalid_argument_type", "Tool arguments must be an object.")
        return dict(value)
    _reject_non_json_argument(value)
    return dict(
        _bridge.call(
            'validate_tool_arguments_from_documents',
            {
                'documents_by_name': dict(documents_by_name),
                'tool_name': tool_name,
                'value': value,
            },
            strict=True,
        )
    )


@dataclass(frozen=True)
class ArgumentAlternatives:
    """A choice between optional arguments, enforced at admission."""

    names: tuple[str, ...]
    exactly_one: bool
    next_action: str


ARGUMENT_ALTERNATIVES: dict[str, ArgumentAlternatives] = {
    "execute": ArgumentAlternatives(
        ("input", "calls"), exactly_one=True,
        next_action="Provide either raw input or a JSON calls batch, never both."),
    "update_task_progress": ArgumentAlternatives(
        ("changes", "tasks", "read"), exactly_one=True,
        next_action=("Pass changes for a patch, tasks with summary for replacement, "
                     "or read={} to inspect without writing.")),
    "browser_preview_page": ArgumentAlternatives(
        ("path", "url"), exactly_one=True,
        next_action=(
            "Pass path for a project .html file, or url for an HTTP(S) page.")),
    "timer_create": ArgumentAlternatives(
        ("check_instruction", "condition_command"), exactly_one=False,
        next_action=(
            "Add check_instruction (model-judged readiness), "
            "condition_command (shell predicate), or both.")),
    "browser_download_url_to_server": ArgumentAlternatives(
        ("url", "text", "selector"), exactly_one=False,
        next_action=(
            "Pass the exact HTTP(S) file url, or text/selector naming a "
            "download link on the open page.")),
    "read_files": ArgumentAlternatives(
        ("path", "reads"), exactly_one=False,
        next_action=(
            "Pass path for one file, or reads with one "
            "{path, start_line?, end_line?} entry per file.")),
    "search_files": ArgumentAlternatives(
        ("pattern", "searches"), exactly_one=False,
        next_action=(
            "Pass pattern for one search, or searches with one "
            "{pattern, path?} entry per operation.")),
    "find_files": ArgumentAlternatives(
        ("pattern", "searches"), exactly_one=False,
        next_action=(
            "Pass pattern for one find, or searches with one "
            "{pattern, path?} entry per operation.")),
    "channel_read": ArgumentAlternatives(
        ("thread", "event_id"), exactly_one=True,
        next_action=(
            "Pass thread (for example dx:gid:123) for a page of its events, "
            "or event_id for one event with its full text.")),
    "search_memories": ArgumentAlternatives(
        ("query", "memory_id"), exactly_one=True,
        next_action=(
            "Pass query to search (mode=owner for what Tofu knows about the "
            "owner), or memory_id to open one item and why it is believed.")),
}


def check_argument_alternatives(tool_name: str, value: Any) -> None:
    """Reject a call that names no alternative, or several for exactly-one."""
    if not isinstance(value, Mapping):
        return
    _bridge.call(
        'check_argument_alternatives',
        {'tool_name': tool_name, 'value': dict(value)},
        sanitize=True,
    )


def clamp_arguments_to_schema(
    value: Any,
    schema: Mapping[str, Any] | None,
    *,
    truncatable: frozenset[str] = frozenset(),
    clamp_exempt: frozenset[str] = frozenset(),
) -> tuple[Any, list[tuple[str, str]]]:
    """Bounds-clamp numeric/array/display-string arguments via pure-Rust `tofu-tools`."""
    try:
        if not isinstance(value, Mapping) or not isinstance(schema, Mapping):
            return value, []
        res = _bridge.call(
            'clamp_arguments_to_schema',
            {
                'value': dict(value),
                'schema': dict(schema),
                'truncatable': sorted(truncatable),
                'clamp_exempt': sorted(clamp_exempt),
            },
            strict=True,
        )
        repairs = [(str(p), str(k)) for p, k in (res.get('repairs') or ())]
        if not res.get('changed'):
            return value, repairs
        return res['value'], repairs
    except RuntimeError:
        raise
    except Exception:
        return value, []


def shorten_display_text(value: str, limit: int) -> str:
    """Fit display text into ``limit`` characters, ending in an ellipsis."""
    return str(_bridge.call('shorten_display_text', {'value': value, 'limit': int(limit)}))


def display_text_warning(path: str, before: Any, after: Any) -> str:
    """Model-facing note for one display argument shortened at the boundary."""
    return str(
        _bridge.call(
            'display_text_warning',
            {
                'path': str(path),
                'before': before if isinstance(before, str) else None,
                'after': after if isinstance(after, str) else None,
            },
        )
    )


def display_text_warnings(original: Any, repaired: Any,
                          repairs: Iterable[tuple[str, str]]) -> list[str]:
    """Notes for every display argument a repair pass shortened."""
    return list(
        _bridge.call(
            'display_text_warnings',
            {
                'original': dict(original) if isinstance(original, Mapping) else original,
                'repaired': dict(repaired) if isinstance(repaired, Mapping) else repaired,
                'repairs': [[str(p), str(k)] for p, k in repairs],
            },
            sanitize=True,
        )
    )


def clamp_tool_arguments_from_documents(
    documents_by_name: Mapping[str, Any] | None,
    tool_name: str,
    value: Any,
) -> tuple[Any, list[tuple[str, str]]]:
    """Bounds-clamp one call against its request-owned contract document."""
    if documents_by_name is None or not isinstance(value, Mapping):
        return value, []
    try:
        res = _bridge.call(
            'clamp_tool_arguments_from_documents',
            {
                'documents_by_name': dict(documents_by_name),
                'tool_name': tool_name,
                'value': dict(value),
            },
            strict=True,
        )
    except (TypeError, ValueError):
        return value, []
    repairs = [(str(p), str(k)) for p, k in (res.get('repairs') or ())]
    if not res.get('changed'):
        return value, repairs
    return res['value'], repairs


def contract_json(contract: ToolContractV2) -> str:
    """Canonical contract document used for hashing and generated docs."""
    return json.dumps(contract.search_document(), ensure_ascii=False,
                      sort_keys=True, separators=(",", ":"))


__all__ = [
    "ARGUMENT_ALTERNATIVES", "ArgumentAlternatives",
    "ToolContractError", "ToolContractV2", "ToolErrorContract",
    "adapt_legacy_tool_contract", "check_argument_alternatives",
    "clamp_arguments_to_schema",
    "clamp_tool_arguments_from_documents", "NEVER_CLAMP_PARAMS",
    "DISPLAY_TEXT_PARAMS", "LONG_CONTENT_PARAMS",
    "compile_execution_contract_documents",
    "contract_json", "decoded_result_description", "display_text_warning", "display_text_warnings",
    "json_type_name", "shorten_display_text",
    "validate_tool_arguments_from_documents",
]
