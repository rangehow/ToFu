"""Generated execution-control constants must come from their canonical contract."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

import pytest

from lib.tasks_pkg.generated_command_control import METHODS, OWNER_METHODS

pytestmark = pytest.mark.unit


def test_generated_protocol_constants_match_the_contract():
    root = Path(__file__).resolve().parents[2]
    script = root / 'scripts' / 'gen_command_control.py'
    result = subprocess.run([sys.executable, str(script), '--check'], cwd=root,
                            capture_output=True, text=True, check=False)
    assert result.returncode == 0, result.stderr
    assert 'channel_outbox_wake' in METHODS
    assert 'channel_outbox_wake' in OWNER_METHODS
