"""Safety guards for Rust SQL authority launch validation."""
from __future__ import annotations

import json
import os
import subprocess

import pytest

from tests.support.rust_sql_authority import rust_authority_binary

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('setting,value,diagnostic', [
    ('TOFU_STORAGE_TEST_BACKEND', 'unknown', 'TOFU_STORAGE_TEST_BACKEND must be sqlite or postgres'),
    ('TOFU_STORAGE_TEST_BACKEND', 'postgres', 'DSN'),
    ('TOFU_STORAGE_CONNECTION_FILE', '/unimplemented-handoff.json', 'connection-file mode'),
    ('TOFU_STORAGE_NATIVE_CHECKPOINT', '{}', 'invalid explicit SQL checkpoint configuration'),
])
def test_invalid_launch_requirement_cannot_be_silently_ignored(tmp_path, setting, value, diagnostic):
    root = tmp_path / 'must-not-open'
    environment = {
        'PATH': os.environ['PATH'],
        'HOME': str(tmp_path),
        'TMPDIR': str(tmp_path),
        'TOFU_STORAGE_PROJECT_ROOT': str(root),
        'TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE': '1',
        'TOFU_STORAGE_TEST_BACKEND': 'sqlite',
        'TOFU_STORAGE_TOKEN': 'isolated-launch-safety-token-' * 2,
        setting: value,
    }
    completed = subprocess.run(
        [str(rust_authority_binary()), 'serve'], env=environment,
        capture_output=True, text=True, timeout=30, check=False,
    )
    assert completed.returncode != 0
    message = json.loads(completed.stdout)
    assert message['type'] == 'storage.error'
    assert diagnostic.lower() in message['diagnostic'].lower()
    assert not (root / 'data' / 'tofu.db').exists()
