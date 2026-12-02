#!/usr/bin/env python3
"""Delegate API v1 model-routing validation & rendering to ``tofu-xtask api-v1-model-routing``."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
from typing import Any

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from scripts.generated_rust import run_xtask, run_xtask_stdout  # noqa: E402

SOURCE = os.path.join(ROOT, 'contracts', 'api_v1_model_routing.yaml')
ENTITY_SCHEMA = os.path.join(ROOT, 'contracts', 'model_routing_v2.schema.json')
RECIPE_SCHEMA = os.path.join(ROOT, 'contracts', 'provider_offering_recipe_v1.schema.json')
_DEFAULT_PYTHON_OUTPUT = os.path.join(ROOT, 'lib', 'generated_api_v1_model_routing.py')
_DEFAULT_TYPESCRIPT_OUTPUT = os.path.join(
    ROOT, 'frontend', 'src', 'api', 'api-v1-model-routing.generated.ts')
_DEFAULT_INFERENCE_DEFAULTS_SOURCE = os.path.join(
    ROOT, 'lib', 'model_info', 'model_inference_defaults.json')
_DEFAULT_INFERENCE_DEFAULTS_OUTPUT = os.path.join(
    ROOT, 'lib', 'model_routing', 'generated_inference_defaults.py')
PYTHON_OUTPUT = _DEFAULT_PYTHON_OUTPUT
TYPESCRIPT_OUTPUT = _DEFAULT_TYPESCRIPT_OUTPUT
INFERENCE_DEFAULTS_SOURCE = _DEFAULT_INFERENCE_DEFAULTS_SOURCE
INFERENCE_DEFAULTS_OUTPUT = _DEFAULT_INFERENCE_DEFAULTS_OUTPUT
CONTRACT_ID = 'tofu.api-v1-model-routing/v1'


def _load_contract() -> dict[str, Any]:
    document = json.loads(
        run_xtask_stdout('api-v1-model-routing', args=('--print-contract',), root=Path(ROOT))
    )
    document['_entity_schema'] = json.loads(Path(ENTITY_SCHEMA).read_text(encoding='utf-8'))
    return document


def _validate_inference_defaults(document: dict[str, Any]) -> None:
    from jsonschema import Draft202012Validator

    defaults = json.loads(Path(INFERENCE_DEFAULTS_SOURCE).read_text(encoding='utf-8'))
    validator = Draft202012Validator({
        '$ref': '#/$defs/inferenceProfile',
        '$defs': document['_entity_schema']['$defs'],
    })
    for group in defaults['groups']:
        for profile in (group['inference_profile'], *group.get('previous_profiles', [])):
            validator.validate(profile)


def render_inference_defaults(document: dict[str, Any]) -> str:
    _validate_inference_defaults(document)
    extra = (
        ('--inference-defaults-source', INFERENCE_DEFAULTS_SOURCE)
        if INFERENCE_DEFAULTS_SOURCE != _DEFAULT_INFERENCE_DEFAULTS_SOURCE else ()
    )
    return run_xtask_stdout(
        'api-v1-model-routing',
        args=('--print-inference-defaults', *extra),
        root=Path(ROOT),
        error_cls=RuntimeError,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    _validate_inference_defaults(_load_contract())
    extra: list[str] = []
    if INFERENCE_DEFAULTS_SOURCE != _DEFAULT_INFERENCE_DEFAULTS_SOURCE:
        extra.extend(['--inference-defaults-source', INFERENCE_DEFAULTS_SOURCE])
    if PYTHON_OUTPUT != _DEFAULT_PYTHON_OUTPUT:
        extra.extend(['--python-output', PYTHON_OUTPUT])
    if TYPESCRIPT_OUTPUT != _DEFAULT_TYPESCRIPT_OUTPUT:
        extra.extend(['--typescript-output', TYPESCRIPT_OUTPUT])
    if INFERENCE_DEFAULTS_OUTPUT != _DEFAULT_INFERENCE_DEFAULTS_OUTPUT:
        extra.extend(['--inference-defaults-output', INFERENCE_DEFAULTS_OUTPUT])
    if args.check:
        extra.append('--check')
    result = run_xtask('api-v1-model-routing', args=extra, root=Path(ROOT))
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
