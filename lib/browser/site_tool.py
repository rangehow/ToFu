"""Explicit read-capability discovery/execution over the existing adapter owner (Rust-backed)."""
from __future__ import annotations

from itertools import islice
import json

from . import _rust_bridge


def site_tool(args: dict, runtime):
    from lib.tools.result_envelope import typed_tool_error
    from .access import is_read_allowed
    from .adapters import (
        AdapterExecutionError, AdapterValidationError, adapter_health,
        get_adapter, invoke_adapter, list_adapters,
    )
    from .network_evidence import redact_value
    from .protocol import BrowserUpgradeRequired

    failure = lambda code, message, retryable=False: typed_tool_error(
        code, message=message, retryable=retryable,
        next_action='Inspect the site operation schema and current browser availability.')

    site, operation = str(args.get('site') or '').strip(), str(args.get('operation') or '').strip()
    try:
        _rust_bridge.call('site_tool_validate_args', {'args': args}, sanitize=True)
        if not site:
            sources = [
                {
                    'site': a.id, 'name': a.name,
                    'operations': [
                        {'operation': c.name, 'purpose': c.description,
                         'available': adapter_health(a, client_id=runtime.client_id, command_name=c.name)['healthy']}
                        for c in a.commands if c.access == 'read'
                    ],
                }
                for a in islice(list_adapters(), 32)
                if all(is_read_allowed(runtime.owner_user_id, 'https://' + d) for d in a.domains)
            ]
            return json.dumps({'sources': sources[:32], 'next': 'Inspect a site for its exact operation input schemas.'}, ensure_ascii=False)
        adapter = get_adapter(site)
        if adapter is None:
            raise AdapterValidationError('Unknown site; call browser_site without arguments to discover sources')
        if not all(is_read_allowed(runtime.owner_user_id, 'https://' + d) for d in adapter.domains):
            return failure('browser_access_denied', 'Site is denied by current browser policy')
        from .workflows import execute_workflow, session_status, validate_session
        if args.get('session_ref') is not None:
            validate_session(args['session_ref'], adapter, runtime)
        kind = str(_rust_bridge.call('site_tool_classify_action', {'args': args}, sanitize=True))
        if kind == 'status':
            return json.dumps(session_status(adapter, runtime), ensure_ascii=False)
        if kind == 'workflow':
            return json.dumps(execute_workflow(adapter, args['workflow'], runtime), ensure_ascii=False)
        if kind == 'inspect':
            from .workflow_contract import WORKFLOW_SCHEMA
            return json.dumps({
                'site': adapter.id, 'name': adapter.name, 'domains': adapter.domains, 'risk': adapter.risk_notice,
                'operations': [c.public_dict() for c in adapter.commands if c.access == 'read'],
                'workflow': {'max_steps': 8, 'max_items_per_foreach': 5, 'max_parallelism': 2, 'max_duration_s': 120},
                'workflow_schema': WORKFLOW_SCHEMA,
            }, ensure_ascii=False)
        command = adapter.command(operation)
        if command.access != 'read':
            raise AdapterValidationError('browser_site exposes only declared read operations')
        result = invoke_adapter(
            adapter.id, command.name, args.get('params', {}), owner_user_id=runtime.owner_user_id,
            client_id=runtime.client_id, cancel_event=getattr(runtime, 'cancel_event', None))
        encoded = json.dumps(redact_value(result, max_string_chars=80000), ensure_ascii=False)
        if len(encoded) > 80000:
            return failure('output_budget_exhausted', 'Site result exceeded 80000 characters; request fewer records or fields.')
        return encoded
    except BrowserUpgradeRequired as exc:
        return failure('browser_upgrade_required', str(exc))
    except AdapterValidationError as exc:
        return failure('invalid_arguments', str(exc))
    except AdapterExecutionError as exc:
        return failure('browser_site_' + exc.code, str(exc), retryable=exc.retryable)
