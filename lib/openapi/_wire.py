"""Project domain schemas through declared HTTP response boundaries (Rust-backed)."""
from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call


def inline_schema_definition(authority: dict, name: str) -> dict:
    """A canonical definition with its local references replaced by their targets."""
    return _tail_call('openapi.inline_schema_definition', {
        'authority': authority,
        'name': name,
    })


def schema_definition(authority: dict, name: str) -> dict:
    """Keep a canonical definition and its reachable local schema resources."""
    return _tail_call('openapi.schema_definition', {
        'authority': authority,
        'name': name,
    })


def rebase_inline_schema_refs(operation: dict, path: str, method: str) -> dict:
    """Embedded JSON Schema fragments resolve against their containing schema."""
    return _tail_call('openapi.rebase_inline_schema_refs', {
        'operation': operation,
        'path': path,
        'method': method,
    })


def project_v4_responses(responses: dict, components: dict, *, success_envelope: bool) -> dict:
    """JSON product successes wrap data; generic HTTP failures are problems."""
    from lib.generated_api_v4 import OPENAPI_DOCUMENT
    return _tail_call('openapi.project_v4_responses', {
        'responses': responses,
        'components': components,
        'success_envelope': bool(success_envelope),
        'template': OPENAPI_DOCUMENT['components']['schemas']['ApiSuccessResponse'],
    })


def native_contract_components(contract_id: str) -> dict:
    if contract_id != 'tofu.conversation-sync/v3':
        return {}
    from lib.conversation_sync.generated_contract import OPENAPI_PARAMETERS, OPENAPI_SCHEMAS
    return _tail_call('openapi.native_contract_components', {
        'contract_id': contract_id,
        'schemas': OPENAPI_SCHEMAS,
        'parameters': OPENAPI_PARAMETERS,
    })


def native_contract_path(contract_id: str, path: str) -> str:
    """Map framework argument names onto the generated public parameter names."""
    if contract_id != 'tofu.conversation-sync/v3':
        return path
    from lib.conversation_sync.generated_contract import OPENAPI_PATHS
    return _tail_call('openapi.native_contract_path', {
        'contract_id': contract_id,
        'path': path,
        'candidates': list(OPENAPI_PATHS),
    })


def native_contract_operation(contract_id: str, path: str, method: str) -> dict | None:
    if contract_id != 'tofu.conversation-sync/v3':
        return None
    from lib.conversation_sync.generated_contract import OPENAPI_PATHS
    operation = OPENAPI_PATHS.get(path, {}).get(method)
    if operation is None:
        return None
    return _tail_call('openapi.native_contract_operation', {
        'contract_id': contract_id,
        'operation': operation,
    })
