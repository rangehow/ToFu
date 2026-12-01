#!/usr/bin/env python3
"""Validate conversation-sync v3 and delegate rendering to tofu-xtask.

Authority: ``contracts/conversation_sync_v3.yaml`` (with HTTP major from
``contracts/api_v4.yaml``). Derived artifacts rendered by
``tofu-xtask conversation-sync`` (packages/tofu-xtask; ``make contracts``
writes them, ``make contracts-check`` checks them):

    lib/conversation_sync/generated_contract.py
    packages/tofu-db/src/generated_system_note_vocabulary.rs
    packages/tofu-db/src/generated_conversation_change_page.rs
    frontend/src/api/conversation-sync.generated.ts

This script keeps the contract's validation invariants and delegates all
rendering to ``tofu-xtask conversation-sync``.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

import yaml


ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

SOURCE = os.path.join(ROOT, 'contracts', 'conversation_sync_v3.yaml')
API_RELEASE_SOURCE = os.path.join(ROOT, 'contracts', 'api_v4.yaml')
XTASK_MANIFEST = os.path.join(ROOT, 'packages', 'tofu-xtask', 'Cargo.toml')
PYTHON_OUTPUT = os.path.join(
    ROOT, 'lib', 'conversation_sync', 'generated_contract.py')
RUST_NOTE_VOCABULARY_OUTPUT = os.path.join(
    ROOT, 'packages', 'tofu-db', 'src', 'generated_system_note_vocabulary.rs')
RUST_CHANGE_PAGE_OUTPUT = os.path.join(
    ROOT, 'packages', 'tofu-db', 'src', 'generated_conversation_change_page.rs')
TYPESCRIPT_OUTPUT = os.path.join(
    ROOT, 'frontend', 'src', 'api', 'conversation-sync.generated.ts')

_HTTP_METHODS = ('get', 'post', 'put', 'patch', 'delete')


class _UniqueKeyLoader(yaml.SafeLoader):
    """YAML loader that turns duplicate contract keys into a hard failure."""


def _construct_unique_mapping(
    loader: _UniqueKeyLoader, node: yaml.MappingNode, deep: bool = False,
) -> dict[Any, Any]:
    mapping: dict[Any, Any] = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        if key in mapping:
            mark = key_node.start_mark
            raise ValueError(
                f'duplicate contract key {key!r} at line {mark.line + 1}'
            )
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


_UniqueKeyLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG,
    _construct_unique_mapping,
)


def _load_contract() -> dict[str, Any]:
    with open(SOURCE, encoding='utf-8') as handle:
        document = yaml.load(handle, Loader=_UniqueKeyLoader)
    if not isinstance(document, dict):
        raise ValueError('conversation sync contract must be an object')
    if document.get('openapi') != '3.1.0':
        raise ValueError('conversation sync contract must use OpenAPI 3.1.0')
    contract_id = document.get('x-tofu-contract')
    if contract_id != 'tofu.conversation-sync/v3':
        raise ValueError('unexpected conversation sync contract id')
    schemas = document.get('components', {}).get('schemas')
    if not isinstance(schemas, dict) or not schemas:
        raise ValueError('conversation sync contract has no schemas')
    operations = _client_operations(document)
    event_operation = next(
        (item for item in operations if item['client_name'] == 'eventsUrl'),
        None,
    )
    if event_operation is None:
        raise ValueError('conversation sync contract must declare eventsUrl')
    if document.get('x-tofu-stream', {}).get('eventSource') != event_operation['path']:
        raise ValueError('x-tofu-stream.eventSource must equal the eventsUrl path')
    multiplexed_operation = next(
        (item for item in operations if item['client_name'] == 'multiplexedEventsUrl'),
        None,
    )
    if (multiplexed_operation is None
            or document.get('x-tofu-stream', {}).get('multiplexedEventSource')
            != multiplexed_operation['path']):
        raise ValueError(
            'x-tofu-stream.multiplexedEventSource must equal the '
            'multiplexedEventsUrl path')
    _command_retry_policy(document)
    _validate_turn_document_owners(schemas)
    _validate_cursor_lineage(document, schemas)
    return document


def _validate_cursor_lineage(document: dict[str, Any], schemas: dict[str, Any]) -> None:
    """The service selects lineage resets from this declaration; keep it closed."""
    lineage = document.get('x-tofu-stream', {}).get('cursorLineage')
    if (not isinstance(lineage, dict)
            or lineage.get('names') != ['authorityEpoch', 'syncSeq', 'changeDigest']):
        raise ValueError(
            'x-tofu-stream.cursorLineage must name authorityEpoch, syncSeq '
            'and changeDigest')
    resets = lineage.get('resetReasons')
    reasons = set(schemas['SyncResetRequired']['properties']['reason']['enum'])
    if (not isinstance(resets, dict)
            or set(resets) != {'changeReplaced', 'lineageUnproven', 'withoutLineage'}
            or not set(resets.values()) <= reasons):
        raise ValueError(
            'x-tofu-stream.cursorLineage.resetReasons must map changeReplaced, '
            'lineageUnproven and withoutLineage to SyncResetRequired reasons')


def _validate_turn_document_owners(schemas: dict[str, Any]) -> None:
    """Keep projection and settlement vocabulary behind named schemas."""
    expected_references = (
        ("TurnRecord", "projection", "TurnProjection"),
        ("TurnRecord", "settlement", "TurnSettlement"),
        ("TurnRuntimeStateChange", "settlement", "TurnSettlement"),
        ("UpdateTurnRequest", "projection", "TurnProjection"),
    )
    for schema_name, property_name, expected_name in expected_references:
        schema = schemas.get(schema_name)
        properties = schema.get("properties") if isinstance(schema, dict) else None
        child = properties.get(property_name) if isinstance(properties, dict) else None
        actual_name = _schema_ref_name(
            child,
            context=f"{schema_name}.{property_name}",
        )
        if actual_name != expected_name:
            raise ValueError(
                f"{schema_name}.{property_name} must reference {expected_name}"
            )
    attempt_event = schemas.get("AttemptEvent")
    event_properties = (
        attempt_event.get("properties") if isinstance(attempt_event, dict) else None
    )
    payload = event_properties.get("payload") if isinstance(event_properties, dict) else None
    payload_properties = payload.get("properties") if isinstance(payload, dict) else None
    for property_name, expected_name in (
        ("projection", "TurnProjection"),
        ("settlement", "TurnSettlement"),
    ):
        child = (
            payload_properties.get(property_name)
            if isinstance(payload_properties, dict) else None
        )
        actual_name = _schema_ref_name(
            child,
            context=f"AttemptEvent.payload.{property_name}",
        )
        if actual_name != expected_name:
            raise ValueError(
                f"AttemptEvent.payload.{property_name} must reference {expected_name}"
            )


def _command_retry_policy(document: dict[str, Any]) -> dict[str, Any]:
    """Validate the one generated retry policy for idempotent commands."""
    policy = document.get('x-tofu-command-retry')
    required = {
        'maxAttempts', 'baseDelayMs', 'minDelayMs', 'maxDelayMs',
        'jitterRatio', 'httpStatuses', 'storageCodes', 'transportCodes',
    }
    if not isinstance(policy, dict) or set(policy) != required:
        raise ValueError(
            'x-tofu-command-retry must declare exactly: '
            + ', '.join(sorted(required))
        )
    for name in ('maxAttempts', 'baseDelayMs', 'minDelayMs', 'maxDelayMs'):
        value = policy[name]
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise ValueError(f'x-tofu-command-retry.{name} must be a non-negative integer')
    if not 2 <= policy['maxAttempts'] <= 10:
        raise ValueError('x-tofu-command-retry.maxAttempts must be between 2 and 10')
    if not policy['minDelayMs'] <= policy['baseDelayMs'] <= policy['maxDelayMs']:
        raise ValueError('x-tofu-command-retry delay bounds are inconsistent')
    jitter = policy['jitterRatio']
    if isinstance(jitter, bool) or not isinstance(jitter, (int, float)) \
            or not 0 <= jitter <= 1:
        raise ValueError('x-tofu-command-retry.jitterRatio must be between 0 and 1')
    statuses = policy['httpStatuses']
    if (
        not isinstance(statuses, list)
        or not statuses
        or any(isinstance(item, bool) or not isinstance(item, int)
               or item < 400 or item > 599 for item in statuses)
        or len(statuses) != len(set(statuses))
    ):
        raise ValueError('x-tofu-command-retry.httpStatuses is invalid')
    for name in ('storageCodes', 'transportCodes'):
        values = policy[name]
        if (
            not isinstance(values, list)
            or not values
            or any(not isinstance(item, str) or not item for item in values)
            or len(values) != len(set(values))
        ):
            raise ValueError(f'x-tofu-command-retry.{name} is invalid')
    return policy


def _schema_ref_name(schema: Any, *, context: str) -> str:
    if not isinstance(schema, dict):
        raise ValueError(f'{context} must be a schema object')
    ref = schema.get('$ref')
    prefix = '#/components/schemas/'
    if not isinstance(ref, str) or not ref.startswith(prefix):
        raise ValueError(f'{context} must reference a named component schema')
    return ref[len(prefix):]


def _parameter(document: dict[str, Any], value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise ValueError('operation parameter must be an object')
    ref = value.get('$ref')
    if not ref:
        return value
    prefix = '#/components/parameters/'
    if not isinstance(ref, str) or not ref.startswith(prefix):
        raise ValueError(f'unsupported parameter reference {ref!r}')
    resolved = document['components'].get('parameters', {}).get(ref[len(prefix):])
    if not isinstance(resolved, dict):
        raise ValueError(f'unknown parameter reference {ref!r}')
    return resolved


def _client_operations(document: dict[str, Any]) -> list[dict[str, Any]]:
    """Return validated client operations in canonical document order."""
    operations: list[dict[str, Any]] = []
    client_names: set[str] = set()
    operation_ids: set[str] = set()
    paths = document.get('paths')
    if not isinstance(paths, dict) or not paths:
        raise ValueError('conversation sync contract has no paths')
    with open(API_RELEASE_SOURCE, encoding='utf-8') as source:
        api_major = yaml.safe_load(source)['x-tofu-api-major']
    if type(api_major) is not int or api_major <= 0:
        raise ValueError('API release contract has an invalid HTTP major')
    http_prefix = f'/api/v{api_major}/'
    for path, path_item in paths.items():
        if not isinstance(path, str) or not path.startswith(http_prefix):
            raise ValueError(f'conversation sync path must use {http_prefix}: {path!r}')
        if not isinstance(path_item, dict):
            raise ValueError(f'path item {path!r} must be an object')
        for method in _HTTP_METHODS:
            operation = path_item.get(method)
            if operation is None:
                continue
            if not isinstance(operation, dict):
                raise ValueError(f'{method.upper()} {path} must be an object')
            client_name = operation.get('x-tofu-client')
            client_kind = operation.get('x-tofu-client-kind', 'json')
            operation_id = operation.get('operationId')
            if not isinstance(client_name, str) or not client_name:
                raise ValueError(f'{method.upper()} {path} has no x-tofu-client')
            if client_name in client_names:
                raise ValueError(f'duplicate x-tofu-client {client_name!r}')
            if not isinstance(operation_id, str) or not operation_id:
                raise ValueError(f'{method.upper()} {path} has no operationId')
            if operation_id in operation_ids:
                raise ValueError(f'duplicate operationId {operation_id!r}')
            if client_kind not in {'json', 'url'}:
                raise ValueError(
                    f'{method.upper()} {path} has invalid x-tofu-client-kind'
                )
            client_names.add(client_name)
            operation_ids.add(operation_id)

            parameters = [
                _parameter(document, value)
                for value in operation.get('parameters', [])
            ]
            path_names = re.findall(r'\{([A-Za-z][A-Za-z0-9_]*)\}', path)
            declared_path_names = {
                str(item.get('name')) for item in parameters
                if item.get('in') == 'path'
            }
            if set(path_names) != declared_path_names:
                raise ValueError(
                    f'{method.upper()} {path} path parameters do not match placeholders'
                )
            query_names = [
                str(item.get('name')) for item in parameters
                if item.get('in') == 'query'
            ]
            raw_fixed_query = operation.get('x-tofu-client-fixed-query', {})
            if not isinstance(raw_fixed_query, dict):
                raise ValueError(
                    f'{method.upper()} {path} x-tofu-client-fixed-query '
                    'must be an object'
                )
            fixed_query: dict[str, str] = {}
            query_parameters = {
                str(item.get('name')): item
                for item in parameters if item.get('in') == 'query'
            }
            for raw_name, raw_value in raw_fixed_query.items():
                name = str(raw_name)
                parameter = query_parameters.get(name)
                if parameter is None:
                    raise ValueError(
                        f'{method.upper()} {path} fixes undeclared query {name!r}'
                    )
                if not isinstance(raw_value, str):
                    raise ValueError(
                        f'{method.upper()} {path} fixed query {name!r} '
                        'must be a string'
                    )
                enum = parameter.get('schema', {}).get('enum')
                if not isinstance(enum, list) or raw_value not in enum:
                    raise ValueError(
                        f'{method.upper()} {path} fixed query {name!r} '
                        'must select a declared enum value'
                    )
                fixed_query[name] = raw_value
            request_body = operation.get('requestBody')
            request_schema = None
            request_body_present = isinstance(request_body, dict)
            if request_body_present and request_body.get('required'):
                request_schema = _schema_ref_name(
                    request_body.get('content', {}).get(
                        'application/json', {},
                    ).get('schema'),
                    context=f'{method.upper()} {path} request body',
                )

            responses = operation.get('responses', {})
            success = responses.get('200') if isinstance(responses, dict) else None
            content = success.get('content', {}) if isinstance(success, dict) else {}
            is_event_stream = 'text/event-stream' in content
            if client_kind == 'url':
                binary_media = [
                    media_type
                    for media_type, media_value in content.items()
                    if media_type.startswith('image/')
                    and isinstance(media_value, dict)
                    and media_value.get('schema', {}).get('format') == 'binary'
                ]
                if (
                    method != 'get'
                    or request_body_present
                    or is_event_stream
                    or not binary_media
                ):
                    raise ValueError(
                        f'{method.upper()} {path} URL client must be a GET '
                        'with binary image responses and no request body'
                    )
                response_schema = None
            else:
                response_schema = _schema_ref_name(
                    content.get(
                        'text/event-stream'
                        if is_event_stream
                        else 'application/json',
                        {},
                    ).get('schema'),
                    context=f'{method.upper()} {path} response',
                )
            operations.append({
                'client_name': client_name,
                'client_kind': client_kind,
                'operation_id': operation_id,
                'path': path,
                'method': method.upper(),
                'path_names': path_names,
                'query_names': query_names,
                'fixed_query': fixed_query,
                'request_schema': request_schema,
                'request_body_present': request_body_present,
                'response_schema': response_schema,
                'event_stream': is_event_stream,
                'idempotent_retry': bool(operation.get('x-tofu-idempotent-retry')),
                'timeout_ms': operation.get('x-tofu-client-timeout-ms'),
            })
    return operations


def _run_xtask(
    *extra_args: str,
    stdin_text: str | None = None,
) -> subprocess.CompletedProcess[str]:
    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=Path(ROOT))
    if cargo is None:
        raise RuntimeError(
            'the conversation-sync renderer needs Rust: no cargo found '
            '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    command = [
        cargo, 'run', '--quiet', '--locked',
        '--manifest-path', XTASK_MANIFEST, '--',
        'conversation-sync', '--root', ROOT,
        *extra_args,
    ]
    return subprocess.run(
        command,
        cwd=ROOT,
        env=environment,
        input=stdin_text,
        capture_output=True,
        text=True,
        check=False,
    )


def render_typescript(document: dict[str, Any]) -> str:
    """Validate and render TypeScript client artifacts via tofu-xtask."""
    _command_retry_policy(document)
    _client_operations(document)
    result = _run_xtask(
        '--print-typescript',
        '--document-stdin',
        stdin_text=json.dumps(document, ensure_ascii=False),
    )
    if result.returncode != 0:
        message = result.stderr.strip().removeprefix('tofu-xtask: ')
        raise ValueError(message or 'tofu-xtask conversation-sync failed')
    return result.stdout


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args()
    _load_contract()
    extra = ('--check',) if args.check else ()
    result = _run_xtask(*extra)
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
