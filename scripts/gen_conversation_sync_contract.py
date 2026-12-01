#!/usr/bin/env python3
"""Delegate conversation-sync v3 validation & rendering to ``tofu-xtask conversation-sync``."""
from __future__ import annotations

import json
import os
from pathlib import Path
import sys
from typing import Any

import yaml

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from scripts.generated_rust import run_xtask_cli, run_xtask_stdout  # noqa: E402

SOURCE = os.path.join(ROOT, 'contracts', 'conversation_sync_v3.yaml')
API_RELEASE_SOURCE = os.path.join(ROOT, 'contracts', 'api_v4.yaml')
PYTHON_OUTPUT = os.path.join(ROOT, 'lib', 'conversation_sync', 'generated_contract.py')
RUST_NOTE_VOCABULARY_OUTPUT = os.path.join(
    ROOT, 'packages', 'tofu-db', 'src', 'generated_system_note_vocabulary.rs')
RUST_CHANGE_PAGE_OUTPUT = os.path.join(
    ROOT, 'packages', 'tofu-db', 'src', 'generated_conversation_change_page.rs')
TYPESCRIPT_OUTPUT = os.path.join(ROOT, 'frontend', 'src', 'api', 'conversation-sync.generated.ts')


class _UniqueKeyLoader(yaml.SafeLoader):
    """YAML loader that rejects duplicate mapping keys."""


def _construct_unique_mapping(loader: _UniqueKeyLoader, node: yaml.MappingNode, deep: bool = False):
    mapping: dict[Any, Any] = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        if key in mapping:
            raise ValueError(f'duplicate contract key {key!r} at line {key_node.start_mark.line + 1}')
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


_UniqueKeyLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _construct_unique_mapping,
)


def _load_contract() -> dict[str, Any]:
    return json.loads(
        run_xtask_stdout('conversation-sync', args=('--print-contract',), root=Path(ROOT))
    )


def render_typescript(document: dict[str, Any]) -> str:
    return run_xtask_stdout(
        'conversation-sync',
        args=('--print-typescript', '--document-stdin'),
        root=Path(ROOT),
        stdin=json.dumps(document, ensure_ascii=False),
    )


def main(argv: list[str] | None = None) -> int:
    return run_xtask_cli('conversation-sync', argv, root=Path(ROOT), description=__doc__)


if __name__ == '__main__':
    raise SystemExit(main())
