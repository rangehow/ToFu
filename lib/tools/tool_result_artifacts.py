"""Native artifact query contracts and producer-owned typed failure projection (pure-Rust backed)."""

from __future__ import annotations

from lib.tool_results.tool_result_query_generated import CONTRACT as _QUERY_CONTRACT
from lib.tools import _rust_bridge as _bridge
from lib.tools.contracts import ToolContractV2, ToolErrorContract
from lib.tools.result_surfaces_generated import CONTRACT as _SURFACE_CONTRACT

_QUERY_ERRORS = tuple(
    ToolErrorContract(code, failure['retryable'], failure['nextAction'])
    for code, failure in _QUERY_CONTRACT['failures'].items()
)

_ARTIFACT_ERRORS = (
    ToolErrorContract(
        'artifact_unavailable', False,
        'Historical evidence is unavailable; a separately authorized source call is a new observation.',
    ),
    *_QUERY_ERRORS,
)


def _decoded_artifact_result_schema(operation: str) -> dict:
    return dict(_bridge.call('decoded_artifact_result_schema', {'operation': str(operation)}))


def _build_contract(entry: dict) -> ToolContractV2:
    return ToolContractV2(
        name=entry['name'],
        namespace=entry['namespace'],
        model_description=entry['model_description'],
        detailed_help=entry['detailed_help'],
        search_metadata=tuple(entry['search_metadata']),
        parameters=entry['parameters'],
        decoded_result_schema=entry['decoded_result_schema'],
        permission='read',
        idempotency='read_only',
        ptc_eligible=True,
        errors=_ARTIFACT_ERRORS,
    )


_DATA = _bridge.call(
    'tool_result_artifact_contracts_data',
    {
        'inherited_model_help': _SURFACE_CONTRACT['artifactProjectionInheritedReferences']['modelHelp'],
        'inherited_help': _SURFACE_CONTRACT['artifactProjectionInheritedReferences']['help'],
        'offsets_field': _SURFACE_CONTRACT['artifactProjectionMatchGroups']['offsetsField'],
    },
)

READ_TOOL_ARTIFACT = _build_contract(_DATA['read'])
SEARCH_TOOL_ARTIFACT = _build_contract(_DATA['search'])
del _DATA

TOOL_RESULT_ARTIFACT_CONTRACTS = (READ_TOOL_ARTIFACT, SEARCH_TOOL_ARTIFACT)
TOOL_RESULT_ARTIFACT_NAMES = frozenset(contract.name for contract in TOOL_RESULT_ARTIFACT_CONTRACTS)


def build_tool_result_artifact_tools() -> list[dict]:
    return [contract.provider_schema() for contract in TOOL_RESULT_ARTIFACT_CONTRACTS]


def _artifact_error(value):
    from lib.tools.result_envelope import typed_tool_error
    error = value.get('error')
    if (value.get('status') != 'error' or not isinstance(error, dict)
            or type(error.get('retryable')) is not bool
            or not isinstance(error.get('code'), str) or not error['code'].strip()):
        return None
    return typed_tool_error(
        error['code'], retryable=error['retryable'],
        message=error.get('message', ''),
        next_action=error.get('nextAction') or error.get('next_action') or '',
    ).error


def artifact_failure_envelope(tool_name: str, value: dict, source: str):
    """Project only this producer's explicit single/all-terminal failure facts."""
    from dataclasses import replace
    from lib.tools.result_envelope import ToolResultEnvelopeV2, nonretryable_batch_error
    error = _artifact_error(value)
    if error is not None:
        metadata = {key: item for key, item in value.items() if key not in {'status', 'error'}}
        extra = {key: item for key, item in value['error'].items()
                 if key not in {'code', 'retryable', 'nextAction', 'next_action', 'message'}}
        if extra:
            metadata['error'] = extra
        return ToolResultEnvelopeV2(
            status='error', error=error,
            summary=error.message or error.code,
            items=(metadata,) if metadata else (),
        ).with_visible_bytes()
    if value.get('status') == 'partial_failure' and isinstance(value.get('items'), list):
        failure = nonretryable_batch_error(_artifact_error(item) for item in value['items'])
        if failure is not None:
            from lib.tools.result_surfaces import project_model_source
            return replace(failure, summary=project_model_source(tool_name, source)).with_visible_bytes()
    return None


__all__ = [
    'READ_TOOL_ARTIFACT', 'SEARCH_TOOL_ARTIFACT',
    'TOOL_RESULT_ARTIFACT_CONTRACTS', 'TOOL_RESULT_ARTIFACT_NAMES',
    'build_tool_result_artifact_tools', 'artifact_failure_envelope',
]
