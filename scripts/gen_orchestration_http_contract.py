#!/usr/bin/env python3
"""Delegate typed browser orchestration request catalogue rendering to ``tofu-xtask``."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..'))
if ROOT not in sys.path:
    sys.path.insert(0, ROOT)

from lib.orchestration.browser_endpoint_contract import (  # noqa: E402
    orchestration_browser_request_contract_dicts,
)
from scripts.generated_rust import run_xtask, run_xtask_stdout  # noqa: E402

TYPESCRIPT_OUTPUT = os.path.join(
    ROOT, 'frontend', 'src', 'features', 'orchestration', 'request-contracts.generated.ts')


def render_typescript() -> str:
    payload = json.dumps(orchestration_browser_request_contract_dicts())
    return run_xtask_stdout(
        'orchestration-http-contract',
        args=('--input-stdin', '--emit-stdout'),
        root=Path(ROOT),
        stdin=payload,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    args = parser.parse_args(argv)
    payload = json.dumps(orchestration_browser_request_contract_dicts())
    extra = ['--input-stdin', *(['--check'] if args.check else [])]
    result = run_xtask('orchestration-http-contract', args=extra, root=Path(ROOT), stdin=payload)
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    return result.returncode


if __name__ == '__main__':
    raise SystemExit(main())
