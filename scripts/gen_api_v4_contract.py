#!/usr/bin/env python3
"""Validate the API v4 contract and delegate artifact rendering to tofu-xtask.

Authority: ``contracts/api_v4.yaml``. The generated server and client outputs

    lib/generated_api_v4_constants.py
    lib/generated_api_v4.py
    clients/python/tofu_sdk/api_v4_generated.py
    clients/typescript/src/api-v4.generated.ts
    android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt
    ios/Sources/TofuClientCore/ApiV4Generated.swift

are rendered by ``tofu-xtask`` (packages/tofu-xtask; ``make contracts`` writes
them, ``make contracts-check`` checks them). This script keeps the contract's
validation invariants and delegates writing (or ``--check``) to
``tofu-xtask api-v4``.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys
from typing import Any

import yaml


ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

SOURCE = os.path.join(ROOT, 'contracts', 'api_v4.yaml')
XTASK_MANIFEST = os.path.join(ROOT, 'packages', 'tofu-xtask', 'Cargo.toml')
OUTPUTS = {
    'server_constants': os.path.join(
        ROOT, 'lib', 'generated_api_v4_constants.py'),
    'server': os.path.join(ROOT, 'lib', 'generated_api_v4.py'),
    'python': os.path.join(
        ROOT, 'clients', 'python', 'tofu_sdk', 'api_v4_generated.py'),
    'typescript': os.path.join(
        ROOT, 'clients', 'typescript', 'src', 'api-v4.generated.ts'),
    'kotlin': os.path.join(
        ROOT, 'android', 'app', 'src', 'main', 'java', 'com', 'tofu',
        'client', 'api', 'ApiV4Generated.kt'),
    'swift': os.path.join(
        ROOT, 'ios', 'Sources', 'TofuClientCore', 'ApiV4Generated.swift'),
}


class _UniqueKeyLoader(yaml.SafeLoader):
    """YAML loader that rejects duplicate keys instead of overwriting them."""


def _construct_unique_mapping(
    loader: _UniqueKeyLoader,
    node: yaml.MappingNode,
    deep: bool = False,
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
        raise ValueError('API v4 contract must be an object')
    if document.get('openapi') != '3.1.0':
        raise ValueError('API v4 contract must use OpenAPI 3.1.0')
    if document.get('x-tofu-contract') != 'tofu.api/v4':
        raise ValueError('unexpected API v4 contract id')
    if document.get('x-tofu-api-major') != 4:
        raise ValueError('API v4 contract must declare major 4')
    if document.get('x-tofu-release-stage') != 'cutover':
        raise ValueError(
            'API v4 must be in cutover stage: product routes and all client '
            'preflight checks are now generated and the release assembly '
            'advances the active major')

    streaming = document.get('x-tofu-sdk-streaming')
    if not isinstance(streaming, dict) or set(streaming) != {
            'maximumLineBytes', 'maximumEventBytes', 'readChunkBytes',
            'overflowStatus', 'overflowCode'}:
        raise ValueError('SDK streaming must declare explicit bounds and overflow behavior')
    for key in ('maximumLineBytes', 'maximumEventBytes', 'readChunkBytes'):
        if type(streaming[key]) is not int or not 1 <= streaming[key] <= 64 * 1024 * 1024:
            raise ValueError(f'invalid SDK streaming byte budget: {key}')
    if not streaming['readChunkBytes'] <= streaming['maximumLineBytes'] <= streaming['maximumEventBytes']:
        raise ValueError('SDK streaming chunk/line/event budgets must be ordered')
    if streaming['overflowStatus'] != 413 or streaming['overflowCode'] != 'stream_resource_exhausted':
        raise ValueError('SDK streaming overflow must be a non-retryable typed failure')

    paths = document.get('paths')
    expected_operations = {
        '/api/v4/meta': 'getApiMeta',
        '/api/v4/openapi.json': 'getApiV4OpenApi',
    }
    if not isinstance(paths, dict) or set(paths) != set(expected_operations):
        raise ValueError('API v4 bootstrap paths must exactly match server routes')
    for path, operation_id in expected_operations.items():
        path_item = paths[path]
        operation = path_item.get('get') if isinstance(path_item, dict) else None
        if not isinstance(operation, dict) or operation.get('operationId') != operation_id:
            raise ValueError(f'{path} must declare GET {operation_id}')

    builds = document.get('x-tofu-minimum-builds')
    if not isinstance(builds, dict) or set(builds) != {'desktop', 'android'}:
        raise ValueError('minimum builds must declare desktop and android')
    if not isinstance(builds['desktop'], str) or not builds['desktop'].strip():
        raise ValueError('desktop minimum build must be a non-empty string')
    if any(
        not component.isdigit()
        for component in builds['desktop'].split('.')
    ):
        raise ValueError('desktop minimum build must be dotted numeric components')
    if isinstance(builds['android'], bool) or not isinstance(builds['android'], int):
        raise ValueError('android minimum build must be an integer version code')

    upgrade = document.get('x-tofu-legacy-upgrade')
    expected_upgrade_keys = {
        'activeByDefault', 'prefixes', 'status', 'upgradeUrl',
    }
    if not isinstance(upgrade, dict) or set(upgrade) != expected_upgrade_keys:
        raise ValueError('legacy upgrade policy has an invalid shape')
    if upgrade['activeByDefault'] is not True:
        raise ValueError('the completed v4 cutover must be active by default')
    if upgrade['prefixes'] != ['/api/v1', '/api/v3']:
        raise ValueError('legacy prefixes must be /api/v1 and /api/v3')
    if upgrade['status'] != 426 or upgrade['upgradeUrl'] != '/api/v4/meta':
        raise ValueError('legacy clients must receive 426 and the v4 meta URL')

    schemas = document.get('components', {}).get('schemas')
    required_schemas = {'ApiMeta', 'ResponseMeta', 'ApiMetaResponse', 'Problem'}
    if not isinstance(schemas, dict) or not required_schemas.issubset(schemas):
        raise ValueError('API v4 contract is missing required schemas')
    return document


def _render(*, check: bool) -> int:
    """Write (or check) the derived outputs with the Rust renderer."""
    from serverctl_pkg.native_engine import resolve_cargo

    cargo, environment = resolve_cargo(os.environ, root=Path(ROOT))
    if cargo is None:
        raise RuntimeError(
            'the API v4 renderer needs Rust: no cargo found '
            '(set CARGO_HOME/RUSTUP_HOME in the environment or .env)')
    command = [
        cargo, 'run', '--quiet', '--locked',
        '--manifest-path', XTASK_MANIFEST, '--',
        'api-v4', '--root', ROOT,
    ]
    if check:
        command.append('--check')
    result = subprocess.run(
        command, cwd=ROOT, env=environment, capture_output=True, text=True, check=False,
    )
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        '--check', action='store_true',
        help='fail when generated artifacts differ without writing them',
    )
    args = parser.parse_args()
    _load_contract()
    return _render(check=args.check)


if __name__ == '__main__':
    raise SystemExit(main())
