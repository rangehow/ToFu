"""lib/openapi/_spec.py — ``build_spec`` document assembly (Rust-backed)."""

from __future__ import annotations

from lib.error_envelope import typed_error_envelope_schema
from lib.log import get_logger
from lib.openapi._schema import _tofu_config_schema
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def build_spec(app, *, title: str = 'Tofu API',
               version: str | None = None,
               description: str = '') -> dict:
    """Walk ``app.url_map`` and build an OpenAPI 3.1 document via Rust."""
    from lib.api_v4 import NativeContractBlueprint
    from lib.generated_api_v4 import OPENAPI_DOCUMENT

    blueprints = getattr(app, 'blueprints', {})
    routes = []
    needs_conv_sync = False
    for rule in app.url_map.iter_rules():
        view = app.view_functions.get(rule.endpoint)
        if view is None:
            continue
        blueprint = blueprints.get(rule.endpoint.rsplit('.', 1)[0])
        native = isinstance(blueprint, NativeContractBlueprint)
        native_contract_id = blueprint.native_contract_id if native else None
        if native_contract_id == 'tofu.conversation-sync/v3':
            needs_conv_sync = True
        required_scopes = getattr(view, '_required_scopes', None)
        routes.append({
            'rule': str(rule.rule),
            'endpoint': rule.endpoint,
            'methods': sorted(rule.methods or ()),
            'meta': getattr(view, '_api_meta', None),
            'required_scopes': list(required_scopes) if required_scopes else None,
            'native_contract_id': native_contract_id,
            'raw_success': bool(getattr(view, 'tofu_raw_success_response', False)),
            'v4_envelope': bool(getattr(blueprint, 'tofu_v4_success_envelope', False)),
            'websocket': bool(getattr(rule, 'websocket', False)),
        })

    conv_sync_contract = None
    if needs_conv_sync:
        from lib.conversation_sync.generated_contract import (
            OPENAPI_PARAMETERS, OPENAPI_PATHS, OPENAPI_SCHEMAS,
        )
        conv_sync_contract = {
            'schemas': OPENAPI_SCHEMAS,
            'parameters': OPENAPI_PARAMETERS,
            'paths': OPENAPI_PATHS,
        }

    return _tail_call('openapi.build_spec', {
        'title': title,
        'version': version,
        'description': description,
        'routes': routes,
        'typed_error_envelope': typed_error_envelope_schema(),
        'tofu_config': _tofu_config_schema(),
        'generated_document': OPENAPI_DOCUMENT,
        'conversation_sync_contract': conv_sync_contract,
    })
