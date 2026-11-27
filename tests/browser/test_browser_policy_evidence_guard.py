"""Historical capability probes cannot start Chrome without an isolation owner."""
from pathlib import Path
import subprocess
import sys

import pytest

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]


def test_historical_browser_probe_has_no_execution_override():
    probe = ROOT / 'docs/evidence/browser-operator-policy-20261127/probe.py'
    result = subprocess.run([sys.executable, str(probe)], cwd=ROOT,
                            capture_output=True, text=True, timeout=10, check=False)
    assert result.returncode != 0
    assert 'Historical probe disabled' in result.stderr
    assert 'destination-IP and Unix/descriptor isolation' in result.stderr
