#!/usr/bin/env python3
"""Validate security and topology invariants in a rendered Tofu Helm release.

Entry point: ``python scripts/check_helm_render.py <helm-template.yaml>``.
Dependency: PyYAML from the repository's locked test toolchain.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
from typing import Any

import yaml


def _load_documents(path: Path) -> list[dict[str, Any]]:
    try:
        parsed = list(yaml.safe_load_all(path.read_text(encoding='utf-8')))
    except (OSError, UnicodeError, yaml.YAMLError) as exc:
        raise RuntimeError(f'cannot parse rendered manifest: {exc}') from exc
    documents = [item for item in parsed if isinstance(item, dict)]
    if len(documents) != len([item for item in parsed if item is not None]):
        raise RuntimeError('rendered manifest contains a non-object document')
    return documents


def validate_rendered_release(documents: list[dict[str, Any]]) -> list[str]:
    """Return every violated default distributed-release invariant."""
    repo_root = str(Path(__file__).resolve().parents[1])
    if repo_root not in sys.path:
        sys.path.insert(0, repo_root)
    from tofu_db import _ops_rust_bridge

    return list(
        _ops_rust_bridge.call(
            'scripts.check_helm_render.validate_rendered_release',
            {'documents': list(documents)},
            sanitize=True,
        )
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path)
    arguments = parser.parse_args(argv)
    try:
        errors = validate_rendered_release(_load_documents(arguments.manifest))
    except RuntimeError as exc:
        print(f'Helm render contract failed: {exc}', file=sys.stderr)
        return 2
    if errors:
        for error in errors:
            print(f'Helm render contract failed: {error}', file=sys.stderr)
        return 1
    print('Helm render contract passed')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
