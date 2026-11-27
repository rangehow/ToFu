"""Checks on the synthetic backend benchmark's reporting and safety helpers."""
from __future__ import annotations

import os
import subprocess
import sys

import pytest

from tests.perf_project_owner.backend_measure import ROOT, percentile, require

pytestmark = pytest.mark.unit


def test_nearest_rank_and_fail_closed():
    require(percentile(list(range(1, 21)), .5) == 10, 'p50 nearest rank')
    require(percentile(list(range(1, 21)), .95) == 19, 'p95 nearest rank')
    program = (
        'from tests.perf_project_owner.backend_measure import require\n'
        'try:\n'
        '    require(False, "expected-refusal")\n'
        'except RuntimeError as error:\n'
        '    if str(error) != "expected-refusal": raise\n'
        'else:\n'
        '    raise RuntimeError("optimized Python bypassed the validity check")\n'
    )
    env = {**os.environ, 'PYTHONPATH': str(ROOT)}
    result = subprocess.run([sys.executable, '-O', '-c', program], cwd=ROOT, env=env,
                            capture_output=True, text=True, check=False)
    require(result.returncode == 0, result.stderr)
