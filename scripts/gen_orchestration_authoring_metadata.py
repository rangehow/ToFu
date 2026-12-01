#!/usr/bin/env python3
"""Delegate browser orchestration authoring metadata derivation & rendering to ``tofu-xtask``."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from lib.orchestration.authoring_contract import authoring_object_sections  # noqa: E402
from lib.orchestration.authoring_contract_registry import (  # noqa: E402
    AUTHORING_OBJECT_SECTION_NAMES,
    RUNTIME_CONTRACT_SECTION_NAMES,
    rolling_optional_section_fields,
)
from lib.orchestration.field_spec_contract import field_spec_schema  # noqa: E402
from lib.orchestration.request_limit_contract import request_limits_contract  # noqa: E402
from lib.orchestration.wire_formats import orchestration_wire_formats  # noqa: E402
from scripts.generated_rust import run_xtask, run_xtask_stdout  # noqa: E402

OUTPUT = os.path.join(
    ROOT, 'frontend', 'src', 'runtime', 'sections',
    'orchestration-authoring-metadata.generated.js')


def _input_bundle() -> str:
    return json.dumps({
        'sections': authoring_object_sections(),
        'authoring_object_section_names': list(AUTHORING_OBJECT_SECTION_NAMES),
        'runtime_contract_section_names': list(RUNTIME_CONTRACT_SECTION_NAMES),
        'rolling_optional_section_fields': {
            k: list(v) for k, v in rolling_optional_section_fields().items()
        },
        'field_spec_schema': field_spec_schema(),
        'request_limits_contract': {
            k: list(v) for k, v in request_limits_contract().items()
        },
        'wire_formats': orchestration_wire_formats(),
    })


def render() -> str:
    full = run_xtask_stdout(
        'orchestration-authoring-metadata',
        args=('--input-stdin', '--emit-stdout'),
        root=Path(ROOT),
        stdin=_input_bundle(),
    )
    return full.split('\n', 1)[1].rstrip('\n') + '\n'


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    extra = ['--input-stdin', *(['--check'] if args.check else [])]
    result = run_xtask(
        'orchestration-authoring-metadata', args=extra, root=Path(ROOT), stdin=_input_bundle(),
    )
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
